// The guest page's datagram lane (`page/datagram.js`, wired in by `page/guest.js`) in Node, with the
// browser, WebTransport and the page package stood in for. The wasm tab owns the packets, the keys, the
// reassembly and the numbering of one frame sequence (its own Rust tests); what is tested here is what the
// page does with them: when it asks for a carrier, what it opens, what it sends, what it hands the decoder
// and the player, and how its counts (the retry waits, the attempt number, Off) behave across attempts and
// reconnects. docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md is the contract: §9.1 states,
// §9.4 retries, §10.2 and §10.4 messages and the carrier, §12.2 paths, §13 the page.
import { registerHooks } from "node:module";
import { test } from "node:test";
import assert from "node:assert/strict";

const STEP = {
  Send: 0, Answer: 1, Jpeg: 2, Pointer: 3, Pending: 4, Refused: 5, Offer: 6, Video: 7, Sound: 8, QualityState: 9, Receiving: 10,
  LaneAnswered: 11, LaneRefused: 12, LaneKeysFailed: 13, LaneSwitched: 14, LaneEnded: 15, PaceStats: 23, MicState: 24,
};
const POINTER = 2;
const SHOWN = 3;
const CHOOSE = 4;
const LISTEN = 12;
const SILENT = 24;
const HELLO = 21;
const H264 = 1;
const HEVC = 2;
const OFFERS = { h264: 0x01, hevc: 0x02, sound: 0x80 };
// The refusals of DATAGRAM_ANSWER (§3.2) and the fallback reasons of §3.6, as the tab's steps number them.
const REFUSED = { noLane: 1, off: 2, size: 3, notVideo: 4, badKey: 5, early: 6 };
const ENDED = { quiet: 1, pageQuiet: 2, storm: 3, carrier: 4, forged: 5, damaged: 6, probe: 7, host: 8 };
const RELAY_MAX = 1148;
const TOKEN = "t".repeat(43);
const CERT = "ab".repeat(32);
const SECOND = 1000;

const standIn = `
export default async function init() { await globalThis.guestPage.loads?.(); }
export const StepKind = ${JSON.stringify(STEP)};
export const QualityPreset = { Native: 0, SharpText: 1, SmoothMotion: 2, LowBandwidth: 3 };
const settings = (manual, scalePermille, priority, maxFps, maxBitrateKbps, reduceAudio) =>
  ({ manual, scalePermille, priority, maxFps, maxBitrateKbps, reduceAudio, free() {} });
export function connectingSentence() { return "Connecting…"; }
export function reconnectingSentence() { return "Reconnecting…"; }
export function qualityDefaults() { return settings(false, 1000, 2, 0, 0, false); }
export function qualityPreset() { return settings(true, 1000, 4, 0, 0, false); }
export function qualityWords() { return new Proxy({}, { get: () => "word" }); }
export function micWords() { return new Proxy({ free() {} }, { get: (t, p) => (p === "free" ? t.free : "word") }); }
export function micStateNote() { return undefined; }
export function micHostDriverMissingOn(host) { return "Install the RDX microphone on " + host + " to use your microphone."; }
export function pickCodec(offered, canH264, canHevc) {
  return offered & ${OFFERS.hevc} && canHevc ? ${HEVC} : offered & ${OFFERS.h264} && canH264 ? ${H264} : 0;
}
export function maxMotion() { return 16384; }
export function maxWheel() { return 4096; }
export function buildVersion() { return "0.2.0"; }
export class WebKey { static make() { return new WebKey(); } get public() { return new Uint8Array(32); } free() {} }
export class WebPassword { free() {} }
export const GuestTab = {
  isPasswordNeeded: () => false,
  start() {
    const state = globalThis.guestPage;
    const seal = (bytes) => bytes;
    // The datagram calls give what the test put in \`dgSteps\`, in order, and an empty step after.
    const dgStep = () => state.dgSteps.shift() ?? globalThis.dgStep();
    return {
      free() { state.freed += 1; },
      hello: () => new Uint8Array([1]),
      take() {
        state.takes += 1;
        return state.next;
      },
      hasFeedback: () => false,
      offersPointer: () => false,
      pointerButtons: (x, y, buttons) => seal(new Uint8Array([${POINTER}, x, y, buttons & 1])),
      releaseKey: () => state.heldKeys.shift(),
      releaseOrdinaryKey: () => undefined,
      shown: (frame) => seal(new Uint8Array([${SHOWN}, frame])),
      choose(codec) {
        state.chosen.push(codec);
        return seal(new Uint8Array([${CHOOSE}, codec]));
      },
      listen: () => seal(new Uint8Array([${LISTEN}])),
      quality: () => seal(new Uint8Array([13])),
      sendDiagnosticsMode: () => new Uint8Array(),
      datagramStats: () => null,
      datagramHello(attempt, carrierMax, relayMax) {
        state.hellos.push({ attempt, carrierMax, relayMax });
        if (state.helloThrows) throw new Error("refused");
        return seal(new Uint8Array([${HELLO}, attempt]));
      },
      datagramSilent(reason) {
        state.silents.push(reason);
        if (state.silentThrows) throw new Error("the tab threw");
        return seal(new Uint8Array([${SILENT}, reason]));
      },
      datagram(bytes, nowUs) {
        state.datagrams.push([[...bytes], nowUs]);
        if (state.datagramThrows) throw new Error("the tab threw");
        return dgStep();
      },
      datagramTimer(nowUs) {
        state.timers.push(nowUs);
        if (state.timerThrows) throw new Error("the tab threw");
        return dgStep();
      },
      datagramDecodeFailed(frame, nowUs) {
        state.decodeFailures.push([frame, nowUs]);
        if (state.decodeFailedThrows) throw new Error("the tab threw");
        return dgStep();
      },
      // Ends a HELLO that is still out, and hands back the SILENT carrier the host is owed as its step's \`stream\`.
      datagramEnd() {
        state.datagramEnds += 1;
        const step = globalThis.dgStep({ stream: seal(new Uint8Array([${SILENT}, 2])) });
        state.endSteps.push(step);
        return step;
      },
    };
  },
};`;
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "./pkg/rdx_guest_page.js") {
      return { url: `data:text/javascript,${encodeURIComponent(standIn)}`, shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
  // The page is always ES modules, whatever the nearest package.json says. A load of guest.js with `appoff` in
  // its query reads the constant that offers the RDX apps as false, so the page connects at once.
  load(url, context, nextLoad) {
    const { pathname, searchParams } = new URL(url);
    if (!pathname.includes("/page/") || !pathname.endsWith(".js")) return nextLoad(url, context);
    const loaded = nextLoad(url, { ...context, format: "module" });
    if (!searchParams.has("appoff")) return loaded;
    const flag = "const APP_OPENS_GUEST_LINKS = true;";
    const source = String(loaded.source);
    assert.ok(source.includes(flag), "guest.js declares the constant on one line");
    return { ...loaded, source: source.replace(flag, "const APP_OPENS_GUEST_LINKS = false;") };
  },
});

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

function element(tag = "div") {
  const listeners = {};
  const node = {
    tag, parent: null, children: [], attributes: {}, style: {}, hidden: false, textContent: "", listeners, classList: classes(),
    rect: { left: 0, top: 0, width: 4, height: 3, right: 4, bottom: 3 }, width: 2, height: 2, draws: [],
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
    dispatch(type, event = {}) {
      const heard = { type, target: node, defaultPrevented: false, isStopped: false, preventDefault() { heard.defaultPrevented = true; }, stopPropagation() { heard.isStopped = true; }, ...event };
      for (let at = node; at; at = at.parent) {
        (at.listeners[type] ?? []).forEach((listener) => listener(heard));
        if (heard.isStopped || heard.bubbles === false) break;
      }
      return heard;
    },
    focus() {
      globalThis.document.activeElement = node;
    },
    getBoundingClientRect: () => node.rect,
    setPointerCapture() {},
    getContext: (kind) => (kind === "webgl" ? null : { drawImage: (image) => node.draws.push(image.tag), clearRect() {} }),
  };
  return node;
}

function walk(root, found = []) {
  found.push(root);
  root.children.forEach((child) => walk(child, found));
  return found;
}

const flush = () => new Promise((resolve) => setImmediate(resolve));

function webCodecs() {
  const decoders = [];
  class VideoDecoder {
    static async isConfigSupported(config) {
      return { supported: true, config };
    }
    constructor({ output, error }) {
      Object.assign(this, { output, error, state: "unconfigured", chunks: [] });
      decoders.push(this);
    }
    configure() {
      this.state = "configured";
    }
    decode(chunk) {
      this.chunks.push(chunk);
    }
    close() {
      this.state = "closed";
    }
    emit(timestamp) {
      this.output({ timestamp, tag: this.chunks.find((sent) => sent.timestamp === timestamp).data[0], close() {} });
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
  return { VideoDecoder, EncodedVideoChunk, decoders };
}

function audioCodecs() {
  const decoders = [];
  class AudioDecoder {
    static async isConfigSupported() {
      return { supported: true };
    }
    constructor() {
      this.chunks = [];
      this.state = "unconfigured";
      decoders.push(this);
    }
    configure() {
      this.state = "configured";
    }
    decode(chunk) {
      this.chunks.push(chunk);
    }
    get decodeQueueSize() {
      return 0;
    }
    close() {}
  }
  class EncodedAudioChunk {
    constructor(init) {
      Object.assign(this, init);
    }
  }
  class AudioContext {
    resume() {
      return Promise.resolve();
    }
    close() {}
  }
  return { AudioDecoder, EncodedAudioChunk, AudioContext, decoders };
}

/// A WebTransport session as Chrome gives one: `ready` and `closed` settle when the test says, datagrams come
/// out of `datagrams.readable` when the test delivers them, and what the page writes is kept. A write that
/// `blocksWrites` never settles, as one into a full queue does not.
function webTransports({ maxDatagramSize = 1211, blocksWrites = false } = {}) {
  const made = [];
  class WebTransport {
    constructor(url, options) {
      Object.assign(this, { url, options, isClosed: false, writes: [] });
      this.ready = new Promise((resolve, reject) => Object.assign(this, { opens: resolve, blocks: reject }));
      this.closed = new Promise((resolve, reject) => Object.assign(this, { ends: resolve, fails: reject }));
      const waiting = [];
      const arrived = [];
      let isFinished = false;
      const reader = {
        read: () =>
          arrived.length > 0
            ? Promise.resolve({ value: arrived.shift(), done: false })
            : isFinished
              ? Promise.resolve({ done: true })
              : new Promise((resolve) => waiting.push(resolve)),
      };
      this.deliver = async (bytes) => {
        const reading = waiting.shift();
        if (reading) reading({ value: Uint8Array.from(bytes), done: false });
        else arrived.push(Uint8Array.from(bytes));
        await flush();
      };
      this.finishReads = () => {
        isFinished = true;
        waiting.splice(0).forEach((reading) => reading({ done: true }));
      };
      const writer = {
        write: (bytes) => {
          this.writes.push([...bytes]);
          return blocksWrites ? new Promise(() => {}) : Promise.resolve();
        },
      };
      this.datagrams = { maxDatagramSize, readable: { getReader: () => reader }, writable: { getWriter: () => writer }, incomingHighWaterMark: 1 };
      made.push(this);
    }
    close() {
      this.isClosed = true;
      this.ends();
      this.finishReads();
    }
  }
  return { WebTransport, made };
}

function deferred() {
  let release;
  const promise = new Promise((resolve) => (release = resolve));
  return { promise, release };
}

/// The protected relay's handouts as the page's `fetch` meets them: every request is kept with what it asked,
/// and is answered, or fails, when the test says. One whose signal aborts rejects, as a browser's fetch does.
function handoutDesk() {
  const asks = [];
  const fetch = (url, init) =>
    new Promise((resolve, reject) => {
      const ask = {
        url,
        init,
        answer: (status, body) => resolve({ status, text: async () => (typeof body === "string" ? body : JSON.stringify(body)) }),
        fail: () => reject(new TypeError("Failed to fetch")),
      };
      init?.signal?.addEventListener("abort", () => reject(new DOMException("The operation was aborted.", "AbortError")));
      asks.push(ask);
    });
  return { fetch, asks };
}

/// What `DatagramStep` gives the page: each `next…` takes one item, `stream` the one SILENT.
globalThis.dgStep = ({ replies = [], frames = [], sounds = [], stream, wakeAt } = {}) => {
  const taking = (list) => {
    const items = [...list];
    return () => items.shift();
  };
  const step = { nextReply: taking(replies), nextFrame: taking(frames), nextSound: taking(sounds), stream: taking(stream ? [stream] : []), wakeAt, free() { step.isFreed = true; } };
  return step;
};

const videoStep = (tag, frame, { key = false, format = H264 } = {}) => ({
  kind: STEP.Video, width: 4, height: 3, frame, key, codec: key ? (format === HEVC ? "hvc1.1.6.L153.B0" : "avc1.640034") : undefined, videoCodec: format, video: () => new Uint8Array([tag]), free() {},
});
const soundStep = (tag, seq) => ({ kind: STEP.Sound, reset: false, pause: false, soundSeq: seq, sound: () => new Uint8Array([tag]), free() {} });

let runs = 0;

/// The page with a browser, loaded once. `search` and `rig` are the address's query and the page root's
/// `data-rig`; `carrier` is whether the root says the relay can give the page a carrier (`data-carrier="wt"`);
/// `transports` is the WebTransport the browser has, or none. `route` is the person's choice on the card the page
/// shows before it connects, where it shows one: "direct" (Connect directly…, then Connect directly behind its
/// warning) or "protected" (Continue in browser); the page's first socket is then opened. With `route: null` the
/// card, the choice and the socket are left to the test. `handout` is whether the root says the relay hands out
/// the direct route (`data-route="handout"`); whatever the page fetches goes to the relay's `desk`. `loads`, where
/// given, is what loading the page package waits for.
async function openPage({ search = "", rig = false, carrier = true, handout = false, route = "direct", transports = webTransports(), web, codecs = webCodecs(), audio, loads } = {}) {
  const desk = handoutDesk();
  const sockets = [];
  const timers = [];
  const clock = { t: 0 };
  const m = element("p");
  const c = element("canvas");
  const body = element("body");
  const documentElement = element("html");
  const window = element("window");
  Object.assign(window, { innerWidth: 800, innerHeight: 600, visualViewport: Object.assign(element("visualViewport"), { scale: 1 }) });
  const document = element("document");
  document.parent = window;
  body.parent = document;
  Object.assign(document, {
    body, documentElement, fullscreenEnabled: true, fullscreenElement: null, activeElement: body, visibilityState: "visible",
    getElementById: (id) => ({ m, c })[id], createElement: element, createElementNS: (_namespace, tag) => element(tag),
  });
  body.append(m, c);
  documentElement.parent = document;
  documentElement.dataset = { ...(carrier ? { carrier: "wt" } : {}), ...(handout ? { route: "handout" } : {}), ...(rig ? { rig: "1" } : {}), ...(web ?? {}) };
  documentElement.requestFullscreen = async () => {};
  const frames = [];
  Object.assign(globalThis, {
    window, document,
    location: { pathname: "/g/LINK", hash: "#secret", search, protocol: "https:", host: "splice.example" },
    history: { replaceState() {} },
    fetch: desk.fetch,
    guestPage: { loads, datagramThrows: false, timerThrows: false, silentThrows: false, decodeFailedThrows: false, heldKeys: [], next: undefined, takes: 0, freed: 0, chosen: [], hellos: [], helloThrows: false, silents: [], datagrams: [], timers: [], decodeFailures: [], datagramEnds: 0, endSteps: [], dgSteps: [] },
    VideoDecoder: codecs?.VideoDecoder,
    EncodedVideoChunk: codecs?.EncodedVideoChunk,
    AudioDecoder: audio?.AudioDecoder,
    EncodedAudioChunk: audio?.EncodedAudioChunk,
    AudioContext: audio?.AudioContext,
    WebTransport: transports?.WebTransport,
    createImageBitmap: async () => ({ width: 4, height: 3, close() {} }),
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
        Object.assign(this, { url, readyState: 0, sent: [], texts: [], isClosed: false });
        sockets.push(this);
      }
      open() {
        this.readyState = 1;
        this.onopen();
      }
      send(data) {
        if (typeof data === "string") this.texts.push(JSON.parse(data));
        else this.sent.push([...data]);
      }
      close() {
        this.readyState = 3;
        this.isClosed = true;
      }
    },
  });
  Object.defineProperty(globalThis, "navigator", { value: {}, configurable: true, writable: true });
  Object.defineProperty(globalThis, "performance", { value: { now: () => clock.t }, configurable: true, writable: true });
  runs += 1;
  await import(`../../page/guest.js?run=${runs}&appoff=1`);
  await flush();
  const page = {
    sockets, codecs, audio, transports: transports?.made ?? [], c, document, window, desk,
    get socket() { return sockets.at(-1); },
    get transport() { return transports.made.at(-1); },
    state: () => globalThis.guestPage,
    sentence: () => m.textContent,
    canvas: c,
    /// Messages the page sent on the newest socket as text, and as bytes by their first byte.
    asks: () => page.socket.texts.filter((text) => text.t === "carrier?"),
    sentTagged: (tag) => page.socket.sent.filter((bytes) => bytes[0] === tag),
    /// A binary message from the host: the step the tab will give for it.
    stream(step) {
      globalThis.guestPage.next = { free() {}, ...step };
      page.socket.onmessage({ data: new ArrayBuffer(8) });
    },
    /// A text message from the relay, an object or the exact text.
    text(message) {
      page.socket.onmessage({ data: typeof message === "string" ? message : JSON.stringify(message) });
    },
    admit() {
      page.stream({ kind: STEP.Answer, input: true });
    },
    offer({ h264 = true, hevc = false, sound = false } = {}) {
      page.stream({ kind: STEP.Offer, offered: (h264 ? OFFERS.h264 : 0) | (hevc ? OFFERS.hevc : 0) | (sound ? OFFERS.sound : 0), offersSound: sound, offersKeys: false });
    },
    /// The host's side of a lane step: `laneReason` and `laneFrom` as the tab reports them.
    lane: (name, extra = {}) => page.stream({ kind: STEP[name], laneReason: 0, ...extra }),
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
    now: () => clock.t,
    pendingTimers: () => timers.length,
    tick: () => frames.splice(0).forEach((callback) => callback(clock.t)),
    close: () => page.socket.onclose({ code: 1006 }),
    click: (node) => node.dispatch("click"),
    find: (matches) => walk(body).find(matches),
    /// The card the page shows, while it shows one: its role, name and description, and its buttons.
    dialog: () => walk(body).find((node) => node.attributes.role === "dialog" && !node.hidden),
    labels: () => walk(page.dialog() ?? element()).filter((node) => node.tag === "button").map((node) => node.textContent),
    press(label) {
      const button = walk(page.dialog() ?? element()).find((node) => node.tag === "button" && node.textContent === label);
      assert.ok(button, `a card offers ${label}`);
      button.dispatch("click");
    },
    /// The person's choice of route on the card, as `route` above names it.
    async choose(route) {
      if (route === "protected") {
        page.press("Continue in browser");
      } else {
        page.press("Connect directly…");
        page.press("Connect directly");
      }
      await flush();
    },
  };
  if (route === null) return page;
  if (page.dialog()) await page.choose(route);
  sockets[0].open();
  await flush();
  return page;
}

/// A page whose host admitted it and offered H.264 (which the browser decodes), so it asks for a carrier.
async function askingPage(options) {
  const page = await openPage(options);
  page.admit();
  page.offer();
  await flush();
  // A picture on the stream, as a host sends one, so that the stream's own media deadline (armed by the codec
  // choice) is not running: the tests that move the clock for minutes are about the lane, not about a stream
  // that went quiet.
  page.stream({ kind: STEP.Jpeg, width: 4, height: 3, frame: undefined, jpeg: () => new Uint8Array([0]) });
  await flush();
  return page;
}

/// The relay's `carrier` answer to an ask, and the page's open carrier: `ready` has resolved.
async function openedCarrier(page, overrides = {}) {
  page.text({ v: 1, t: "carrier", carrier: "wt", url: "https://relay.example/l", token: TOKEN, max: RELAY_MAX, ...overrides });
  await flush();
  const { transport } = page;
  transport.opens();
  await flush();
  return transport;
}

/// A page past HELLO: asked, carrier open, HELLO sent and the host's ANSWER read, so it is Probing.
async function probingPage(options) {
  const page = await askingPage(options);
  const transport = await openedCarrier(page);
  page.lane("LaneAnswered");
  return { page, transport };
}

/// A Probing page whose host switched it to datagrams from frame 5.
async function datagramPage(options) {
  const { page, transport } = await probingPage(options);
  page.lane("LaneSwitched", { laneFrom: 5 });
  await flush();
  return { page, transport };
}

// ---------------------------------------------------------------------------------------------
// When the page may try (§9.1, §15).

test("the page asks for a carrier only once it is admitted and has chosen video, and only where datagrams may be tried", async () => {
  const cases = [
    ["admitted, video chosen", {}, (page) => { page.admit(); page.offer(); }, 1],
    ["not yet admitted", {}, (page) => page.offer(), 0],
    ["no offer yet", {}, (page) => page.admit(), 0],
    ["the session sends JPEG (nothing chosen)", {}, (page) => { page.admit(); page.offer({ h264: false }); }, 0],
    ["no WebTransport in the browser", { transports: null }, (page) => { page.admit(); page.offer(); }, 0],
  ];
  for (const [name, options, drive, asked] of cases) {
    const page = await openPage(options);
    drive(page);
    await flush();
    assert.equal(page.asks().length, asked, name);
  }
});

test("the development switch is honoured only on a page whose root carries data-rig", async () => {
  const cases = [
    ["rig and datagrams=off", { rig: true, search: "?datagrams=off" }, 0],
    ["rig and no switch", { rig: true }, 1],
    ["rig and another value", { rig: true, search: "?datagrams=on" }, 1],
    ["no rig and datagrams=off", { search: "?datagrams=off" }, 1],
  ];
  for (const [name, options, asked] of cases) {
    const page = await askingPage(options);
    assert.equal(page.asks().length, asked, name);
  }
});

// ---------------------------------------------------------------------------------------------
// The connect-time choice of route (Q23; docs/superpowers/specs/2026-11-15-guest-route-choice-scope.md §2, §4).

/// A page whose host admitted it and offered H.264, its stream opened after the choice the test made.
async function admitAfterChoice(page) {
  page.socket.open();
  await flush();
  page.admit();
  page.offer();
  await flush();
}

test("the route is offered only where the lane can run, after the browser and never as the default, and nothing is dialled until it is chosen", async () => {
  const cases = [
    ["a relay with a carrier, a browser with WebTransport and a video decoder", {}, true],
    ["a relay that hands out the direct route", { carrier: false, handout: true }, true],
    ["a relay without a carrier", { carrier: false }, false],
    ["no WebTransport in the browser", { transports: null }, false],
    ["no video decoder in the browser", { codecs: null }, false],
    ["the rig's development switch", { rig: true, search: "?datagrams=off" }, false],
    ["a relay that hands out the route, and no WebTransport in the browser", { carrier: false, handout: true, transports: null }, false],
  ];
  for (const [name, options, isOffered] of cases) {
    const page = await openPage({ ...options, route: null });
    if (!isOffered) {
      assert.equal(page.dialog(), undefined, `${name}: no card`);
      await admitAfterChoice(page);
      assert.deepEqual(page.socket.texts, [], `${name}: the page connects at once, as before, and asks the relay nothing`);
      assert.deepEqual(page.desk.asks, [], `${name}: nor asks for a handout`);
      continue;
    }
    assert.deepEqual(page.labels(), ["Continue in browser", "Connect directly…"], name);
    assert.equal(page.document.activeElement.textContent, "Continue in browser", `${name}: the protected route has the focus`);
    assert.equal(page.sockets.length, 0, `${name}: nothing is dialled while the card shows`);
    page.press("Connect directly…");
    await flush();
    assert.equal(page.sockets.length, 0, `${name}: nor while its warning shows`);
    assert.deepEqual(page.desk.asks, [], `${name}: and nothing is asked`);
  }
});

test("the protected route, however it is chosen, tries no datagrams; only Connect directly behind the warning does", async () => {
  const ways = [
    ["Continue in browser", (page) => page.press("Continue in browser"), 0],
    ["the warning's Use the protected route", (page) => {
      page.press("Connect directly…");
      page.press("Use the protected route");
    }, 0],
    ["Escape on the warning", (page) => {
      page.press("Connect directly…");
      page.document.activeElement.dispatch("keydown", { key: "Escape" });
    }, 0],
    ["Connect directly behind the warning", (page) => {
      page.press("Connect directly…");
      page.press("Connect directly");
    }, 1],
  ];
  for (const [name, choose, asked] of ways) {
    const page = await openPage({ route: null });
    choose(page);
    await flush();
    assert.equal(page.dialog(), undefined, `${name}: the card goes`);
    assert.equal(page.sockets.length, 1, `${name}: the page connects`);
    await admitAfterChoice(page);
    assert.equal(page.asks().length, asked, name);
  }
  // On a relay that hands out the route, the protected route dials that relay at once and asks it for nothing.
  for (const [name, choose] of ways.slice(0, 3)) {
    const page = await openPage({ route: null, carrier: false, handout: true });
    choose(page);
    await flush();
    assert.deepEqual(page.desk.asks, [], `${name}, handout: no handout is asked for`);
    assert.equal(page.socket?.url, "wss://splice.example/g/LINK?side=guest", `${name}, handout: the protected relay is dialled`);
    await admitAfterChoice(page);
    assert.equal(page.asks().length, 0, `${name}, handout`);
  }
});

test("the warning is a dialog named by its question and described by its words, with the protected route first and focused", async () => {
  const page = await openPage({ route: null });
  page.press("Connect directly…");
  const card = page.dialog();
  assert.equal(card.attributes["aria-label"], "Connect directly?");
  const described = card.attributes["aria-describedby"].split(" ").map((id) => walk(card).find((node) => node.id === id));
  assert.ok(described.length > 0 && described.every((node) => node?.tag === "p" && node.textContent !== ""), "each id names a paragraph of the card");
  assert.ok(
    described.some((node) => node.textContent === "Your internet address then reaches the relay server directly instead of through Cloudflare, so the relay's hosting provider can see it too. On either relay route, RDX's relay and the person who sent this link can see your address. The computer you're viewing cannot unless you and the host later allow direct peer-to-peer."),
    "the warning names the relay's hosting provider on the direct route only",
  );
  assert.deepEqual(page.labels(), ["Use the protected route", "Connect directly"]);
  assert.equal(page.document.activeElement.textContent, "Use the protected route");
});

test("the route chosen is kept for the page's reconnects and the person's Reconnect, and is not asked again", async () => {
  const page = await openPage({ route: "protected" });
  page.admit();
  page.offer();
  await flush();
  page.close();
  page.advance(250);
  await flush();
  assert.equal(page.sockets.length, 2, "the page reconnects with no card");
  await admitAfterChoice(page);
  assert.equal(page.asks().length, 0, "the protected route is kept");

  const direct = await askingPage();
  direct.click(direct.find((node) => node.attributes["aria-label"] === "Disconnect"));
  assert.equal(direct.dialog().attributes["aria-describedby"], undefined, "the warning's description does not outlive it");
  direct.press("Reconnect");
  await flush();
  assert.equal(direct.sockets.length, 2, "Reconnect connects with no second choice");
  await admitAfterChoice(direct);
  assert.equal(direct.asks().length, 1, "the direct route is kept");
});

test("on the direct route input stays on the stream while video is on datagrams, and a held button is let go on blur or a hidden page", async () => {
  const leaving = [
    ["blur", (page) => page.window.dispatch("blur")],
    ["a hidden page", (page) => {
      page.document.visibilityState = "hidden";
      page.document.dispatch("visibilitychange");
    }],
  ];
  for (const [name, leave] of leaving) {
    const { page, transport } = await datagramPage();
    const writes = transport.writes.length;
    page.c.dispatch("pointerdown", { clientX: 1, clientY: 1, pointerId: 7, isPrimary: true, pointerType: "mouse", button: 0, buttons: 1 });
    leave(page);
    assert.deepEqual(page.sentTagged(POINTER).map((bytes) => bytes[3]), [1, 0], `${name}: the press, then its release, on the stream`);
    assert.equal(transport.writes.length, writes, `${name}: nothing of the input went as a datagram`);
  }
});

// ---------------------------------------------------------------------------------------------
// The offer in mid-session (§13.6, D8).

const STALL = 600;
const OFFER_LABEL = "Connect directly…";

/// The page on the route it was given, admitted with input, its host's offer read (keys too, where asked) and a
/// first H.264 picture drawn.
async function showingPage({ keys = false, ...options } = {}) {
  const page = await openPage({ route: "protected", ...options });
  page.admit();
  page.stream({ kind: STEP.Offer, offered: OFFERS.h264, offersSound: false, offersKeys: keys });
  await flush();
  showFrame(page, 1, { key: true });
  return page;
}

function showFrame(page, frame, options) {
  page.stream(videoStep(1, frame, options));
  page.codecs.decoders.at(-1)?.emit(frame);
  page.tick();
}

/// A frame of two chunks on the stream, the second `gap` ms after the first.
function chunkedFrame(page, frame, gap = STALL) {
  page.stream({ kind: STEP.Receiving });
  page.advance(gap);
  showFrame(page, frame);
}

/// The first node of the page that `matches`, while it can be seen.
function seen(page, matches) {
  const isSeen = (node) => {
    for (let at = node; at; at = at.parent) if (at.hidden) return false;
    return true;
  };
  return walk(page.document.body).find((node) => matches(node) && isSeen(node));
}

/// The control that offers the route, while it can be seen.
function routeControl(page) {
  return seen(page, (node) => node.classList.contains("route-offer"));
}

test("two stalls inside a frame within a minute on the protected route offer the route, in plain sight and taking nothing", async () => {
  const page = await showingPage();
  chunkedFrame(page, 2);
  assert.equal(routeControl(page), undefined, "one stall is not enough");
  page.advance(10 * SECOND);
  const focused = page.document.activeElement;
  chunkedFrame(page, 3);
  const control = routeControl(page);
  assert.ok(control, "the second within a minute offers it");
  assert.equal(control.tag, "button");
  assert.equal(control.textContent, OFFER_LABEL);
  assert.equal(control.attributes.type, "button");
  assert.equal(control.attributes["aria-haspopup"], "dialog");
  assert.equal(page.dialog(), undefined, "no card opens by itself");
  assert.equal(page.document.activeElement, focused, "and the focus stays where it was");

  const apart = await showingPage();
  chunkedFrame(apart, 2);
  apart.advance(61 * SECOND);
  chunkedFrame(apart, 3);
  assert.equal(routeControl(apart), undefined, "stalls more than a minute apart are not counted together");
  chunkedFrame(apart, 4, STALL - 101);
  assert.equal(routeControl(apart), undefined, "a gap under 500 ms is no stall");
});

test("a slow first frame after a choice of codec is no stall, nor is a stall while the page is hidden", async () => {
  // A decoder failure chooses the codec again, and the page then waits for a key frame, as it does after the
  // host's answer: the wait for the first chunk is not a stall, and a stall inside the frame after still is.
  const waiting = await showingPage();
  for (const frame of [2, 3]) {
    waiting.codecs.decoders.at(-1).fail();
    waiting.advance(STALL);
    waiting.stream({ kind: STEP.Receiving });
    showFrame(waiting, frame, { key: true });
  }
  assert.equal(routeControl(waiting), undefined, "two slow first chunks");
  chunkedFrame(waiting, 4);
  chunkedFrame(waiting, 5);
  assert.ok(routeControl(waiting), "while two stalls inside frames on the same page offer it");

  const hidden = await showingPage();
  hidden.document.visibilityState = "hidden";
  hidden.document.dispatch("visibilitychange");
  chunkedFrame(hidden, 2);
  chunkedFrame(hidden, 3);
  hidden.document.visibilityState = "visible";
  hidden.document.dispatch("visibilitychange");
  chunkedFrame(hidden, 4);
  assert.equal(routeControl(hidden), undefined, "the stalls of a hidden page are not counted");
  hidden.stream({ kind: STEP.Receiving });
  hidden.document.visibilityState = "hidden";
  hidden.document.dispatch("visibilitychange");
  hidden.advance(STALL);
  hidden.document.visibilityState = "visible";
  hidden.document.dispatch("visibilitychange");
  showFrame(hidden, 5);
  assert.equal(routeControl(hidden), undefined, "nor is a gap that spans a hidden period");
});

test("the route is offered in mid-session only where the lane can run, on video and on the protected route", async () => {
  const cases = [
    ["a relay without a carrier", { carrier: false }],
    ["no WebTransport in the browser", { transports: null }],
    ["the rig's development switch", { rig: true, search: "?datagrams=off" }],
    ["the direct route chosen at connect", { route: "direct" }],
  ];
  for (const [name, options] of cases) {
    const page = await showingPage(options);
    chunkedFrame(page, 2);
    chunkedFrame(page, 3);
    assert.equal(routeControl(page), undefined, name);
  }
  // Video was chosen, then the decoder gave up to JPEG: the page's own JPEG gate, not the lack of video, must refuse.
  const jpeg = await showingPage();
  for (let failure = 1; failure <= 3; failure += 1) {
    jpeg.stream(videoStep(1, 10 + failure, { key: true }));
    jpeg.codecs.decoders.at(-1).fail();
  }
  assert.equal(jpeg.state().chosen.at(-1), 0, "the decoder gave up to JPEG");
  for (let frame = 1; frame <= 3; frame += 1) {
    jpeg.stream({ kind: STEP.Receiving });
    jpeg.advance(STALL);
    jpeg.stream({ kind: STEP.Jpeg, width: 4, height: 3, frame, jpeg: () => new Uint8Array([0]) });
    await flush();
  }
  assert.equal(jpeg.canvas.width, 4, "a JPEG picture was drawn, so the page is in its picture state");
  assert.equal(routeControl(jpeg), undefined, "a session on JPEG");
});

test("declining the route in mid-session, by its button or by Escape, is final for the page load, and the relay is asked nothing", async () => {
  const ways = [
    ["Use the protected route", (page) => page.press("Use the protected route")],
    ["Escape", (page) => page.document.activeElement.dispatch("keydown", { key: "Escape" })],
  ];
  for (const [name, decline] of ways) {
    const page = await showingPage();
    chunkedFrame(page, 2);
    chunkedFrame(page, 3);
    page.click(routeControl(page));
    assert.equal(page.dialog().attributes["aria-label"], "Connect directly?", name);
    assert.deepEqual(page.labels(), ["Use the protected route", "Connect directly"], name);
    assert.equal(page.document.activeElement.textContent, "Use the protected route", `${name}: the protected route has the focus`);
    assert.deepEqual(page.socket.texts, [], `${name}: nothing goes to the relay while the warning shows`);
    decline(page);
    await flush();
    assert.equal(page.dialog(), undefined, `${name}: the card goes`);
    assert.equal(routeControl(page), undefined, `${name}: and the control with it`);
    for (let frame = 4; frame <= 7; frame += 1) chunkedFrame(page, frame);
    assert.equal(routeControl(page), undefined, `${name}: later stalls never bring it back`);
    page.close();
    page.advance(250);
    await admitAfterChoice(page);
    showFrame(page, 1, { key: true });
    for (let frame = 2; frame <= 4; frame += 1) chunkedFrame(page, frame);
    assert.equal(routeControl(page), undefined, `${name}: nor do they after a reconnect`);
    assert.deepEqual(page.sockets.flatMap((socket) => socket.texts), [], `${name}: no carrier is ever asked for`);
    assert.equal(page.transports.length, 0, `${name}: and no WebTransport opened`);
  }
});

test("Connect directly in mid-session moves video to datagrams on the same socket, after letting go of held keys and buttons", async () => {
  const page = await showingPage({ keys: true });
  chunkedFrame(page, 2);
  chunkedFrame(page, 3);
  page.c.dispatch("pointerdown", { clientX: 1, clientY: 1, pointerId: 7, isPrimary: true, pointerType: "mouse", button: 0, buttons: 1 });
  page.state().heldKeys.push(new Uint8Array([40, 1]));
  page.click(routeControl(page));
  assert.deepEqual(page.socket.texts, [], "nothing is asked while the warning shows");
  page.press("Connect directly");
  await flush();
  assert.equal(page.dialog(), undefined, "the card goes");
  assert.equal(routeControl(page), undefined, "and the control with it");
  assert.deepEqual(page.sentTagged(POINTER).map((bytes) => bytes[3]), [1, 0], "the held button is let go on the stream");
  assert.deepEqual(page.sentTagged(40), [[40, 1]], "and the held key");
  assert.equal(page.asks().length, 1, "the page asks for a carrier");
  const transport = await openedCarrier(page);
  assert.deepEqual(page.sentTagged(HELLO), [[HELLO, 0]]);
  page.lane("LaneAnswered");
  page.lane("LaneSwitched", { laneFrom: 5 });
  page.state().dgSteps.push(globalThis.dgStep({ frames: [videoStep(9, 5, { key: true })] }));
  await transport.deliver([1]);
  assert.deepEqual(page.codecs.decoders.at(-1).chunks.at(-1).data, new Uint8Array([9]), "video comes by datagrams");
  assert.equal(page.sockets.length, 1, "on the same socket: nothing reconnected");
  assert.equal(page.socket.isClosed, false);
  assert.equal(page.sentence(), "");
  assert.equal(seen(page, (node) => node.textContent === "Connected directly"), undefined, "a single relay shows no route indicator");
  assert.deepEqual(page.desk.asks, [], "and asks for no handout");
});

test("Connect directly while the page reconnects asks on its next connection", async () => {
  const page = await showingPage();
  chunkedFrame(page, 2);
  chunkedFrame(page, 3);
  page.close();
  page.click(routeControl(page));
  page.press("Connect directly");
  page.advance(250);
  await admitAfterChoice(page);
  assert.equal(page.sockets.length, 2);
  assert.equal(page.asks().length, 1, "the next connection asks for a carrier");
});

test("Disconnect over the warning leaves the offer standing, and the page's end closes the warning with no choice", async () => {
  const page = await showingPage();
  chunkedFrame(page, 2);
  chunkedFrame(page, 3);
  page.click(routeControl(page));
  page.click(page.find((node) => node.attributes["aria-label"] === "Disconnect"));
  page.press("Reconnect");
  await admitAfterChoice(page);
  showFrame(page, 1, { key: true });
  assert.ok(routeControl(page), "the offer stands after Reconnect");
  assert.deepEqual(page.sockets.flatMap((socket) => socket.texts), [], "and nothing was chosen");

  page.click(routeControl(page));
  page.socket.onclose({ code: 4003 });
  assert.equal(page.dialog(), undefined, "the warning closes when the page shows its sentence");
  assert.equal(routeControl(page), undefined);
  assert.notEqual(page.sentence(), "");
});

// ---------------------------------------------------------------------------------------------
// Text messages (§10.2, §13.1).

test("a text message is read only while an ask is outstanding, and never reaches the tab", async () => {
  const page = await openPage();
  const carrier = { v: 1, t: "carrier", carrier: "wt", url: "https://relay.example/l", token: TOKEN, max: RELAY_MAX };
  page.text(carrier);
  page.text({ v: 1, t: "no-carrier" });
  page.admit();
  page.offer();
  await flush();
  assert.equal(page.asks().length, 1);
  const takes = page.state().takes;
  assert.deepEqual(page.transports, [], "a carrier offered before any ask is ignored");
  page.text(carrier);
  await flush();
  assert.equal(page.transports.length, 1, "the answer to an ask is taken");
  page.text(carrier);
  await flush();
  assert.equal(page.transports.length, 1, "a second one, no ask outstanding, is ignored");
  assert.equal(page.state().takes, takes, "no text message reached the tab");
  assert.equal(page.sentence(), "Connecting…", "still opening, nothing ended");
});

test("a text message that breaks §10.2 is ignored and leaves the ask outstanding", async () => {
  const ok = { v: 1, t: "carrier", carrier: "wt", url: "https://relay.example/l", token: TOKEN, max: RELAY_MAX };
  const broken = [
    ["another v", { ...ok, v: 2 }],
    ["an unknown kind", { ...ok, t: "carrier-ready" }],
    ["a missing token", { ...ok, token: undefined }],
    ["a short token", { ...ok, token: "t".repeat(42) }],
    ["a token that is not base64url", { ...ok, token: "+".repeat(43) }],
    ["a max that is not an integer", { ...ok, max: 1148.5 }],
    ["a carrier that is not wt", { ...ok, carrier: "quic" }],
    ["a url with a query", { ...ok, url: "https://relay.example/l?x=1" }],
    ["a url that is not https", { ...ok, url: "http://relay.example/l" }],
    ["a certificate hash of the wrong shape", { ...ok, cert_sha256: "AB".repeat(32) }],
    ["not an object", "[1]"],
    ["not JSON", "carrier"],
    ["a duplicate key", `{"v":1,"t":"carrier","t":"no-carrier","carrier":"wt","url":"https://relay.example/l","token":"${TOKEN}","max":1148}`],
    ["over 1024 bytes", { ...ok, padding: "x".repeat(1100) }],
  ];
  for (const [name, message] of broken) {
    const page = await askingPage();
    page.text(message);
    await flush();
    assert.deepEqual(page.transports, [], `${name}: no carrier is opened`);
    page.text(ok);
    await flush();
    assert.equal(page.transports.length, 1, `${name}: the ask was still waiting, and the real answer is taken`);
  }
});

test("an unknown field of a carrier answer is ignored", async () => {
  const page = await askingPage();
  page.text({ v: 1, t: "carrier", carrier: "wt", url: "https://relay.example/l", token: TOKEN, max: RELAY_MAX, later: { nested: [1] } });
  await flush();
  assert.equal(page.transports.length, 1);
});

test("private/loopback/localhost carrier URLs are refused on non-rig pages and allowed on rig pages", async () => {
  const v4 = (...octets) => octets.join(".");
  const privateHosts = [
    `${v4(127, 0, 0, 1)}:4443`,
    v4(10, 0, 0, 1),
    v4(100, 64, 0, 1),
    v4(169, 254, 169, 254),
    "[::1]:4443",
    "[::ffff:7f00:1]:4443",
    "localhost:4443",
    "sub.localhost:4443",
  ];
  for (const host of privateHosts) {
    const prod = await askingPage({ rig: false });
    prod.text({ v: 1, t: "carrier", carrier: "wt", url: `https://${host}/l`, token: TOKEN, max: RELAY_MAX });
    await flush();
    assert.deepEqual(prod.transports, [], `non-rig refuses carrier at ${host}`);

    const rig = await askingPage({ rig: true });
    rig.text({ v: 1, t: "carrier", carrier: "wt", url: `https://${host}/l`, token: TOKEN, max: RELAY_MAX });
    await flush();
    assert.equal(rig.transports.length, 1, `rig accepts carrier at ${host}`);
  }
});

// ---------------------------------------------------------------------------------------------
// Asking (§9.1).

test("no-carrier, or no answer in 7 s, leaves the session on the stream and asks no more on that connection", async () => {
  for (const answer of ["no-carrier", "silence"]) {
    const page = await askingPage();
    if (answer === "no-carrier") page.text({ v: 1, t: "no-carrier" });
    else page.advance(7 * SECOND - 1);
    assert.equal(page.state().hellos.length, 0);
    if (answer === "silence") {
      assert.equal(page.asks().length, 1, "still waiting a moment before 7 s");
      page.advance(1);
    }
    page.advance(10 * 60 * SECOND);
    assert.equal(page.asks().length, 1, `${answer}: no second ask`);
    assert.deepEqual(page.transports, []);
    assert.equal(page.sentence(), "", `${answer}: nothing visible changed`);
    assert.equal(page.socket.isClosed, false, `${answer}: the stream goes on`);
    page.close();
    page.advance(300);
    await flush();
    page.socket.open();
    await flush();
    page.admit();
    page.offer();
    await flush();
    assert.equal(page.asks().length, 1, `${answer}: a new stream connection asks at once, no fallback was counted`);
  }
});

// ---------------------------------------------------------------------------------------------
// The carrier (§10.4).

test("the carrier is opened at the url and token with unreliable datagrams required", async () => {
  const page = await askingPage();
  await openedCarrier(page);
  assert.equal(page.transport.url, `https://relay.example/l/${TOKEN}`);
  assert.deepEqual(page.transport.options, { requireUnreliable: true });
  assert.equal(page.transport.datagrams.incomingHighWaterMark, 128);
});

test("cert_sha256 pins the carrier's certificate only on a page whose root carries data-rig", async () => {
  for (const rig of [true, false]) {
    const page = await askingPage({ rig });
    page.text({ v: 1, t: "carrier", carrier: "wt", url: "https://relay.example/l", token: TOKEN, max: RELAY_MAX, cert_sha256: CERT });
    await flush();
    const hashes = page.transport.options.serverCertificateHashes;
    if (rig) assert.deepEqual(hashes, [{ algorithm: "sha-256", value: new Uint8Array(32).fill(0xab) }]);
    else assert.equal(hashes, undefined, "a production page never trusts a certificate by its hash");
    assert.equal(page.transport.options.requireUnreliable, true);
  }
});

test("HELLO goes with the page's attempt number and the smaller of the carrier's and the relay's size", async () => {
  const page = await askingPage({ transports: webTransports({ maxDatagramSize: 1211 }) });
  await openedCarrier(page, { max: 1148 });
  assert.deepEqual(page.state().hellos, [{ attempt: 0, carrierMax: 1211, relayMax: 1148 }]);
  assert.deepEqual(page.sentTagged(HELLO), [[HELLO, 0]]);
});

test("a carrier that does not open, opens late or has too small a datagram leaves the stream untouched and counts one fallback", async () => {
  const cases = [
    ["ready rejects", async (page) => { page.text({ v: 1, t: "carrier", carrier: "wt", url: "https://relay.example/l", token: TOKEN, max: RELAY_MAX }); await flush(); page.transport.blocks(new Error("blocked")); }],
    ["ready takes 3 s", async (page) => { page.text({ v: 1, t: "carrier", carrier: "wt", url: "https://relay.example/l", token: TOKEN, max: RELAY_MAX }); await flush(); page.advance(3 * SECOND); }],
    ["a datagram under 1024", async (page) => { await openedCarrier(page, { max: 1000 }); }],
  ];
  for (const [name, drive] of cases) {
    const page = await askingPage();
    const takes = page.state().takes;
    await drive(page);
    await flush();
    assert.deepEqual(page.state().hellos, [], `${name}: no HELLO`);
    assert.equal(page.transport.isClosed, true, `${name}: the carrier is closed`);
    assert.equal(page.sentence(), "", `${name}: nothing visible`);
    assert.equal(page.socket.isClosed, false, `${name}: the stream is open`);
    assert.equal(page.state().takes, takes, `${name}: the stream's messages are all the tab saw`);
    page.advance(10 * SECOND - 1);
    assert.equal(page.asks().length, 1, `${name}: one fallback means 10 s`);
    page.advance(1);
    assert.equal(page.asks().length, 2, `${name}: asked again`);
  }
});

test("a WebTransport that throws on construction is a fallback too", async () => {
  const page = await askingPage();
  globalThis.WebTransport = class {
    constructor() {
      throw new TypeError("a URL the CSP refuses");
    }
  };
  page.text({ v: 1, t: "carrier", carrier: "wt", url: "https://relay.example/l", token: TOKEN, max: RELAY_MAX });
  await flush();
  page.advance(10 * SECOND);
  assert.equal(page.asks().length, 2);
  assert.equal(page.sentence(), "");
});

// ---------------------------------------------------------------------------------------------
// The attempt (§9.1, §12.2).

test("Hello, Probing and Datagram follow the host's steps, and the carrier's datagrams reach the tab only while an attempt is accepted", async () => {
  const page = await askingPage();
  const transport = await openedCarrier(page);
  await transport.deliver([1]);
  assert.deepEqual(page.state().datagrams, [], "in Hello no datagram is taken");
  page.lane("LaneAnswered");
  await transport.deliver([2, 2]);
  assert.deepEqual(page.state().datagrams.map(([bytes]) => bytes), [[2, 2]], "in Probing the tab takes them");
  page.lane("LaneSwitched", { laneFrom: 5 });
  await flush();
  assert.equal(page.state().timers.length, 1, "the SWITCH is followed at once by the timer call that hands on the held frames");
  await transport.deliver([3]);
  assert.equal(page.state().datagrams.length, 2, "in Datagram too");
  page.lane("LaneEnded", { laneReason: ENDED.carrier, laneFrom: 9 });
  await transport.deliver([4]);
  assert.equal(page.state().datagrams.length, 2, "after the attempt ended the keys are gone and no datagram is given to the tab");
  assert.equal(transport.isClosed, false, "the carrier stays open for the next attempt of this stream connection");
});

test("a datagram is answered from the carrier's handler, never waiting for a write or a timer", async () => {
  const { page, transport } = await probingPage({ transports: webTransports({ blocksWrites: true }) });
  const timersBefore = page.pendingTimers();
  page.state().dgSteps.push(globalThis.dgStep({ replies: [[8, 8], [32, 1]] }), globalThis.dgStep({ replies: [[9]] }));
  await transport.deliver([1]);
  assert.deepEqual(transport.writes, [[8, 8], [32, 1]], "every reply is written as the datagram is handled");
  await transport.deliver([2]);
  assert.deepEqual(transport.writes.at(-1), [9], "a write that never settles holds nothing up");
  assert.equal(page.pendingTimers(), timersBefore, "no timer was needed to answer");
});

test("what the tab says it wants next is a timer call at that time, on a hidden page too", async () => {
  const { page, transport } = await probingPage();
  page.document.visibilityState = "hidden";
  page.document.dispatch("visibilitychange");
  page.advance(50);
  page.state().dgSteps.push(globalThis.dgStep({ wakeAt: 130_000 }));
  await transport.deliver([1]);
  page.advance(79);
  assert.deepEqual(page.state().timers, [], "not before it");
  page.advance(1);
  assert.deepEqual(page.state().timers, [130_000], "at it, on the page's clock in microseconds");
});

test("frames from datagrams go to the decoder like stream frames and are acknowledged in one rising sequence", async () => {
  const page = await askingPage();
  const transport = await openedCarrier(page);
  page.lane("LaneAnswered");
  page.stream(videoStep(1, 1, { key: true }));
  const decoder = page.codecs.decoders.at(-1);
  decoder.emit(1);
  page.tick();
  page.state().dgSteps.push(globalThis.dgStep({ frames: [videoStep(2, 5, { key: true }), videoStep(3, 6)] }));
  page.lane("LaneSwitched", { laneFrom: 5 });
  await flush();
  assert.deepEqual(decoder.chunks.map((chunk) => [chunk.timestamp, chunk.type, chunk.data[0]]), [[1, "key", 1], [5, "key", 2], [6, "delta", 3]]);
  for (const timestamp of [5, 6]) {
    decoder.emit(timestamp);
    page.tick();
  }
  assert.deepEqual(page.sentTagged(SHOWN), [[SHOWN, 1], [SHOWN, 5], [SHOWN, 6]], "Shown for every frame, on either path");
  assert.equal(transport.isClosed, false);
});

test("sound from either path plays in order, and an older packet is dropped without an error", async () => {
  const audio = audioCodecs();
  const page = await openPage({ audio });
  page.admit();
  page.offer({ sound: true });
  await flush();
  page.click(page.find((node) => node.textContent === "Turn on sound"));
  await flush();
  const decoder = audio.decoders[0];
  const transport = await openedCarrier(page);
  assert.equal(page.sentTagged(LISTEN).length, 1);
  page.lane("LaneAnswered");
  page.stream(soundStep(10, 5));
  page.state().dgSteps.push(globalThis.dgStep({ sounds: [soundStep(11, 7), soundStep(12, 6)] }));
  await transport.deliver([1]);
  page.stream(soundStep(13, 6));
  page.stream(soundStep(14, 8));
  assert.deepEqual(decoder.chunks.map((chunk) => chunk.data[0]), [10, 11, 14], "seq 5, 7, 8 play; 6 is older than 7 on both paths and dropped");
  assert.equal(page.sentence(), "Connecting…", "no error, nothing ended");
  assert.equal(page.socket.isClosed, false);
});

test("a datagram sound packet is ignored where the person never turned the sound on, not an error", async () => {
  const { page, transport } = await probingPage();
  page.state().dgSteps.push(globalThis.dgStep({ sounds: [soundStep(1, 1)] }));
  await transport.deliver([1]);
  assert.equal(page.sentence(), "");
  assert.equal(page.socket.isClosed, false, "a stream sound packet the page never asked for ends the session; a datagram one does not");
});

// ---------------------------------------------------------------------------------------------
// Leaving the attempt: SILENT, OVER, SWITCH to the stream (§3.5, §9.1).

test("the carrier closing in Probing sends one SILENT, and a SWITCH to datagrams that crossed it sends no second", async () => {
  const { page, transport } = await probingPage();
  transport.ends();
  await flush();
  assert.deepEqual(page.state().silents, [2], "SILENT carrier");
  assert.deepEqual(page.sentTagged(SILENT), [[SILENT, 2]]);
  page.lane("LaneSwitched", { laneFrom: 5 });
  transport.fails(new Error("again"));
  await flush();
  assert.deepEqual(page.state().silents, [2], "no second SILENT after the crossing SWITCH");
  page.lane("LaneEnded", { laneReason: ENDED.pageQuiet, laneFrom: 9 });
  assert.equal(page.sentence(), "", "the page waited for the host's end and the session went on");
});

test("a SWITCH to datagrams that crossed a SILENT from Probing leaves the stream's deadline armed, so a stream that died quietly still reconnects", async () => {
  const { page, transport } = await probingPage();
  transport.ends();
  await flush();
  page.lane("LaneSwitched", { laneFrom: 5 });
  await flush();
  page.advance(29 * SECOND);
  assert.equal(page.sockets.length, 1, "not before the stream's wait");
  page.advance(2 * SECOND);
  assert.equal(page.sockets.length, 2, "the host's SWITCH back never came, and the page reconnects");
});

test("the carrier closing in Datagram sends SILENT carrier once", async () => {
  const { page, transport } = await datagramPage();
  transport.fails(new Error("closed"));
  transport.finishReads();
  await flush();
  assert.deepEqual(page.state().silents, [2]);
});


test("a carrier that closed while the HELLO was out ends the attempt through the tab and sends the SILENT it hands back", async () => {
  const page = await askingPage();
  const transport = await openedCarrier(page);
  transport.ends();
  await flush();
  assert.equal(page.state().datagramEnds, 1);
  assert.deepEqual(page.sentTagged(SILENT), [[SILENT, 2]], "the step's stream bytes, on the stream");
  assert.ok(page.state().endSteps[0].isFreed, "the step is freed");
  assert.deepEqual(page.state().silents, [], "the tab's own SILENT, not a second one");
  // The tab reads the host's ANSWER to that HELLO as Pending, and its OVER as the attempt's end.
  page.stream({ kind: STEP.Pending });
  assert.equal(page.state().hellos.length, 1, "Pending starts nothing");
  page.lane("LaneEnded", { laneReason: ENDED.carrier });
  assert.equal(page.sentence(), "");
  assert.equal(page.socket.isClosed, false);
  page.advance(10 * SECOND);
  assert.equal(page.asks().length, 2, "after the fallback's wait the page asks for a carrier again");
});

test("a SILENT the tab owes for what it saw is sent on the stream, and a failed key exchange sends its own", async () => {
  const { page, transport } = await datagramPage();
  page.state().dgSteps.push(globalThis.dgStep({ stream: [24, 3] }));
  await transport.deliver([1]);
  assert.deepEqual(page.sentTagged(SILENT), [[24, 3]]);
  transport.ends();
  await flush();
  assert.deepEqual(page.state().silents, [], "the tab's SILENT was the attempt's one");
  const keys = await askingPage();
  await openedCarrier(keys);
  keys.lane("LaneKeysFailed", { reply: () => new Uint8Array([24, 5]) });
  assert.deepEqual(keys.sentTagged(SILENT), [[24, 5]]);
});

test("a decoder failure on datagram video asks the host through RECOVER, and only giving a codec up chooses again, without arming the stream's deadline", async () => {
  // HEVC first and H.264 after, so that giving HEVC up is a choice of a codec and not of JPEG. The codec choice
  // armed the stream's deadline, and the SWITCH cleared it.
  const page = await openPage();
  page.admit();
  page.offer({ hevc: true });
  await flush();
  const transport = await openedCarrier(page);
  page.lane("LaneAnswered");
  page.lane("LaneSwitched", { laneFrom: 5 });
  await flush();
  const chosen = page.state().chosen.length;
  const failures = [];
  for (const frame of [5, 6, 7]) {
    page.state().dgSteps.push(globalThis.dgStep({ frames: [videoStep(1, frame, { key: true, format: HEVC })] }));
    await transport.deliver([1]);
    page.codecs.decoders.at(-1).fail();
    failures.push(page.state().decodeFailures.length);
  }
  assert.deepEqual(failures, [1, 2, 2], "the first two failures are RECOVER reason 3");
  assert.deepEqual(page.state().decodeFailures.map(([frame]) => frame), [5, 6], "naming the frame the decoder held");
  assert.deepEqual(page.state().chosen.slice(chosen), [H264], "the third gives HEVC up and chooses H.264, as on the stream");
  page.advance(10 * 60 * SECOND);
  assert.equal(page.sockets.length, 1, "the choice arms no stream deadline while video is on datagrams, so nothing reconnects");
  assert.equal(page.socket.isClosed, false);
});

test("a decoder failure on the stream chooses the codec again, as it always has", async () => {
  const { page } = await probingPage();
  page.stream(videoStep(1, 1, { key: true }));
  const chosen = page.state().chosen.length;
  page.codecs.decoders.at(-1).fail();
  assert.equal(page.state().chosen.length, chosen + 1);
  assert.deepEqual(page.state().decodeFailures, []);
});

test("while video is on datagrams the stream's media deadline is not armed, and it is armed again for the frame the stream returns at", async () => {
  // The codec choice armed the stream's deadline, and no stream picture has cleared it.
  const page = await openPage();
  page.admit();
  page.offer();
  await flush();
  await openedCarrier(page);
  page.lane("LaneAnswered");
  page.lane("LaneSwitched", { laneFrom: 5 });
  await flush();
  const stream = page.socket;
  page.advance(10 * 60 * SECOND);
  assert.equal(page.sentence(), "Connecting…");
  assert.equal(stream.isClosed, false, "ten minutes with no stream frame is not a dead stream while video is on datagrams");
  page.lane("LaneEnded", { laneReason: ENDED.carrier, laneFrom: 99 });
  page.advance(29 * SECOND);
  assert.equal(stream.isClosed, false);
  page.advance(2 * SECOND);
  assert.equal(page.sockets.length, 2, "past the stream's own wait for the frame, the page reconnects as it does for any silent stream");
});

test("a SILENT sent from Datagram arms the stream's deadline, so a stream that died quietly still reconnects", async () => {
  const cases = [
    ["the carrier closes", async (page, transport) => { transport.ends(); await flush(); }],
    ["the tab owes one", async (page, transport) => {
      page.state().dgSteps.push(globalThis.dgStep({ stream: [24, 3] }));
      await transport.deliver([1]);
    }],
  ];
  for (const [name, drive] of cases) {
    const { page, transport } = await datagramPage();
    page.advance(10 * 60 * SECOND);
    assert.equal(page.sockets.length, 1, `${name}: no deadline while video is on datagrams`);
    await drive(page, transport);
    assert.equal(page.sentTagged(SILENT).length, 1, `${name}: a SILENT went`);
    page.advance(29 * SECOND);
    assert.equal(page.sockets.length, 1, `${name}: not before the stream's wait`);
    page.advance(2 * SECOND);
    assert.equal(page.sockets.length, 2, `${name}: the host's SWITCH back never came, and the page reconnects`);
  }
});

test("a throw while handling a datagram or the tab's timer ends the carrier, and is reported", async () => {
  for (const timer of [false, true]) {
    const { page, transport } = await probingPage();
    const reported = [];
    const report = console.error;
    console.error = (...args) => reported.push(args);
    try {
      if (timer) {
        page.state().dgSteps.push(globalThis.dgStep({ wakeAt: 100_000 }));
        await transport.deliver([1]);
        page.state().timerThrows = true;
        page.advance(100);
      } else {
        page.state().datagramThrows = true;
        await transport.deliver([1]);
      }
      await flush();
    } finally {
      console.error = report;
    }
    assert.equal(reported.length, 1, `timer=${timer}: reported once`);
    assert.equal(typeof reported[0][1], "string", `timer=${timer}: logs only a safe error name, not raw Error/stack`);
    assert.equal(transport.isClosed, true, `timer=${timer}: the carrier is not left open and unread`);
    assert.deepEqual(page.sentTagged(SILENT), [[SILENT, 2]], `timer=${timer}: the host is told the carrier went`);
  }
});

test("a throw from the tab while switching, on a decoder failure or for the carrier's SILENT falls back to the stream, and the session goes on", async () => {
  const cases = [
    ["the SWITCH's timer call", async () => {
      const { page, transport } = await probingPage();
      page.state().timerThrows = true;
      page.lane("LaneSwitched", { laneFrom: 5 });
      await flush();
      return { page, transport, silents: [[SILENT, 2]] };
    }],
    ["the decoder failure's RECOVER", async () => {
      const { page, transport } = await datagramPage();
      page.state().dgSteps.push(globalThis.dgStep({ frames: [videoStep(1, 5, { key: true })] }));
      await transport.deliver([1]);
      const chosen = page.state().chosen.length;
      page.state().decodeFailedThrows = true;
      page.codecs.decoders.at(-1).fail();
      await flush();
      assert.equal(page.state().chosen.length, chosen, "the fallback brings the key frame back on the stream, so nothing is chosen again");
      return { page, transport, silents: [[SILENT, 2]] };
    }],
    ["the SILENT for a carrier that went", async () => {
      const { page, transport } = await datagramPage();
      page.state().silentThrows = true;
      transport.ends();
      await flush();
      return { page, transport, silents: [] };
    }],
  ];
  const afterwards = [
    ["the host switches back", (page, label) => {
      page.lane("LaneEnded", { laneReason: ENDED.carrier, laneFrom: 6 });
      page.stream(videoStep(2, 6, { key: true }));
      page.codecs.decoders.at(-1).emit(6);
      page.advance(60 * SECOND);
      assert.equal(page.sockets.length, 1, `${label}: video goes on on the stream, with no reconnect`);
      assert.equal(page.socket.isClosed, false, label);
    }],
    ["the stream died quietly", (page, label) => {
      page.advance(29 * SECOND);
      assert.equal(page.sockets.length, 1, label);
      page.advance(2 * SECOND);
      assert.equal(page.sockets.length, 2, `${label}: the stream's deadline runs, as after any SILENT from Datagram, and the page reconnects`);
    }],
  ];
  for (const [name, drive] of cases) {
    for (const [then, check] of afterwards) {
      const reported = [];
      const report = console.error;
      console.error = (...args) => reported.push(args);
      let outcome;
      try {
        outcome = await drive();
      } finally {
        console.error = report;
      }
      const { page, transport, silents } = outcome;
      assert.equal(reported.length, 1, `${name}: reported once`);
      assert.equal(transport.isClosed, true, `${name}: the carrier counts as lost`);
      assert.deepEqual(page.sentTagged(SILENT), silents, `${name}: the host is told where the tab can say it`);
      assert.equal(page.sentence(), "", `${name}: the session is not ended`);
      assert.equal(page.socket.isClosed, false, `${name}: on the same socket`);
      check(page, `${name}, ${then}`);
    }
  }
});

test("a page whose decoder gave up to JPEG tries no more datagrams", async () => {
  const page = await askingPage();
  await openedCarrier(page);
  page.lane("LaneRefused", { laneReason: REFUSED.notVideo });
  for (let failure = 1; failure <= 3; failure += 1) {
    page.stream(videoStep(1, failure, { key: true }));
    page.codecs.decoders.at(-1).fail();
  }
  assert.equal(page.state().chosen.at(-1), 0, "the page chose JPEG");
  page.advance(60 * SECOND);
  assert.equal(page.state().hellos.length, 1, "a HELLO would only be refused as not_video and counted as a fallback");
});

// ---------------------------------------------------------------------------------------------
// Counts, retries and Off (§9.4).

test("transient fallbacks wait 10 s, then 60 s, then recover periodically every 120 s instead of latching Off", async () => {
  const page = await askingPage();
  await openedCarrier(page);
  page.lane("LaneAnswered");
  page.lane("LaneEnded", { laneReason: ENDED.quiet });
  page.advance(10 * SECOND - 1);
  assert.equal(page.state().hellos.length, 1, "no new HELLO before the first 10 s wait is over");
  page.advance(1);
  assert.equal(page.state().hellos.length, 2, "the carrier was kept, so the retry is a HELLO with no new ask");
  assert.equal(page.asks().length, 1);

  page.lane("LaneAnswered");
  page.lane("LaneEnded", { laneReason: ENDED.probe });
  page.advance(60 * SECOND - 1);
  assert.equal(page.state().hellos.length, 2, "the second wait is 60 s");
  page.advance(1);
  assert.equal(page.state().hellos.length, 3);

  page.lane("LaneAnswered");
  page.lane("LaneEnded", { laneReason: ENDED.storm });
  page.advance(120 * SECOND - 1);
  assert.equal(page.state().hellos.length, 3, "the third wait caps at host-aligned 120 s");
  page.advance(1);
  assert.equal(page.state().hellos.length, 4, "recovers after 3rd transient fallback");

  page.lane("LaneRefused", { laneReason: REFUSED.notVideo });
  page.advance(120 * SECOND);
  assert.equal(page.state().hellos.length, 5, "continues periodic 120 s recovery on transient fallbacks");
  assert.equal(page.transport.isClosed, false, "carrier stays reusable across transient retries");
  assert.deepEqual(page.state().hellos.map((hello) => hello.attempt), [0, 1, 2, 3, 4], "the attempt number rises with each HELLO");
  assert.equal(page.sentence(), "");
});

test("security and protocol failures (Forged, Damaged, KeysFailed, Refusal Off/Size/BadKey/unknown) latch Off permanently across timers, reconnects, and online events", async () => {
  const fatalCases = [
    ["Fallback::Forged", (page) => { page.lane("LaneAnswered"); page.lane("LaneEnded", { laneReason: ENDED.forged }); }],
    ["Fallback::Damaged", (page) => { page.lane("LaneAnswered"); page.lane("LaneEnded", { laneReason: ENDED.damaged }); }],
    ["LaneKeysFailed", (page) => { page.lane("LaneKeysFailed", { reply: () => new Uint8Array([24, 5]) }); }],
    ["Refusal::Off", (page) => { page.lane("LaneRefused", { laneReason: REFUSED.off }); }],
    ["Refusal::Size", (page) => { page.lane("LaneRefused", { laneReason: REFUSED.size }); }],
    ["Refusal::BadKey", (page) => { page.lane("LaneRefused", { laneReason: REFUSED.badKey }); }],
    ["Unknown refusal", (page) => { page.lane("LaneRefused", { laneReason: 99 }); }],
  ];
  for (const [label, trigger] of fatalCases) {
    const page = await askingPage();
    await openedCarrier(page);
    trigger(page);
    assert.equal(page.transport.isClosed, true, `${label}: fatal latch closes carrier immediately`);
    page.advance(24 * 60 * 60 * SECOND);
    assert.equal(page.state().hellos.length, 1, `${label}: never retries after 24 hours`);
    assert.equal(page.asks().length, 1, `${label}: never asks again`);
    page.window.dispatch("online");
    page.advance(10 * SECOND);
    assert.equal(page.state().hellos.length, 1, `${label}: browser online event never clears security latch`);
    assert.equal(page.asks().length, 1, `${label}: online event never re-asks after security latch`);
    page.close();
    page.advance(250);
    await flush();
    page.socket.open();
    await flush();
    page.admit();
    page.offer();
    await flush();
    page.advance(60 * 60 * SECOND);
    assert.equal(page.asks().length, 0, `${label}: stays permanently Off on a new stream connection`);
  }
});

test("sustained healthy datagrams reset transient fallback count after 30 s, and repeated open failures cap at 5 min until online", async () => {
  // 1. Healthy-datagram decay: after 2 fallbacks, 30 s in datagram phase resets backoff back to 10 s.
  const healthy = await askingPage();
  await openedCarrier(healthy);
  healthy.lane("LaneAnswered");
  healthy.lane("LaneEnded", { laneReason: ENDED.quiet });
  healthy.advance(10 * SECOND);
  healthy.lane("LaneAnswered");
  healthy.lane("LaneEnded", { laneReason: ENDED.carrier });
  healthy.advance(60 * SECOND);
  assert.equal(healthy.state().hellos.length, 3);
  healthy.lane("LaneAnswered");
  healthy.lane("LaneSwitched", { laneFrom: 1 });
  // Stay healthy on datagrams for 30 s -> transient fallback counter resets to 0.
  healthy.advance(30 * SECOND);
  healthy.lane("LaneEnded", { laneReason: ENDED.quiet, laneFrom: 5 });
  healthy.advance(10 * SECOND - 1);
  assert.equal(healthy.state().hellos.length, 3, "waits fresh 10 s after healthy decay");
  healthy.advance(1);
  assert.equal(healthy.state().hellos.length, 4, "healthy decay reset backoff from 120 s back to 10 s");

  // 2. Repeated carrier open failures (UDP-blocked network) back off 10 s -> 60 s -> 120 s -> 300 s,
  //    and a browser online event recovers immediately.
  const blocked = await askingPage();
  const failOpen = async () => {
    blocked.socket.onmessage({ data: JSON.stringify({ v: 1, t: "carrier", carrier: "wt", url: "https://wt.example/l", token: "T".repeat(43), max: 1148 }) });
    blocked.transport.blocks(new Error("UDP blocked"));
    await flush();
  };
  await failOpen(); // failure 1 -> 10 s
  blocked.advance(10 * SECOND);
  assert.equal(blocked.asks().length, 2, "open failure 1 retries after 10 s");
  await failOpen(); // failure 2 -> 60 s
  blocked.advance(60 * SECOND);
  assert.equal(blocked.asks().length, 3, "open failure 2 retries after 60 s");
  await failOpen(); // failure 3 -> 120 s
  blocked.advance(120 * SECOND);
  assert.equal(blocked.asks().length, 4, "open failure 3 retries after 120 s");
  await failOpen(); // failure 4 -> 300 s (5 min cap)
  blocked.advance(120 * SECOND);
  assert.equal(blocked.asks().length, 4, "4th consecutive open failure does not hammer at 120 s");
  blocked.advance(180 * SECOND - 1);
  assert.equal(blocked.asks().length, 4, "still waiting before 300 s");
  blocked.advance(1);
  assert.equal(blocked.asks().length, 5, "retries after 300 s cap");
  await failOpen(); // failure 5 -> 300 s wait armed
  blocked.window.dispatch("online");
  assert.equal(blocked.asks().length, 6, "browser online event resets opening-failure backoff immediately");
});

test("an early refusal counts no fallback and moves the next try to at least 10 s on", async () => {
  const page = await askingPage();
  await openedCarrier(page);
  for (let refusal = 1; refusal <= 4; refusal += 1) {
    page.lane("LaneRefused", { laneReason: REFUSED.early });
    page.advance(10 * SECOND - 1);
    assert.equal(page.state().hellos.length, refusal, `refusal ${refusal}: not before 10 s`);
    page.advance(1);
    assert.equal(page.state().hellos.length, refusal + 1, `refusal ${refusal}: and then it tries again, so no fallback was counted`);
  }
});

test("a no_lane refusal closes the carrier, counts no fallback and asks again from the start after 10 s", async () => {
  const page = await askingPage();
  const first = await openedCarrier(page);
  for (let refusal = 1; refusal <= 4; refusal += 1) {
    page.lane("LaneRefused", { laneReason: REFUSED.noLane });
    assert.equal(page.transport.isClosed, true);
    page.advance(10 * SECOND - 1);
    assert.equal(page.asks().length, refusal);
    page.advance(1);
    assert.equal(page.asks().length, refusal + 1, `refusal ${refusal}`);
    await openedCarrier(page);
  }
  assert.notEqual(page.transport, first, "a new carrier each time");
});

test("an off refusal is the end of datagrams for the page's life", async () => {
  const page = await askingPage();
  await openedCarrier(page);
  page.lane("LaneRefused", { laneReason: REFUSED.off });
  assert.equal(page.transport.isClosed, true);
  page.advance(24 * 60 * 60 * SECOND);
  assert.equal(page.asks().length, 1);
  assert.equal(page.state().hellos.length, 1);
});

test("a reconnect keeps the counts: the wait, the attempt number and Off", async () => {
  const page = await askingPage();
  const first = await openedCarrier(page);
  page.lane("LaneRefused", { laneReason: REFUSED.early });
  page.close();
  assert.equal(first.isClosed, true, "the old stream's carrier goes with it");
  page.advance(250);
  await flush();
  assert.equal(page.sockets.length, 2, "the page reconnects");
  page.socket.open();
  await flush();
  page.admit();
  page.offer();
  await flush();
  assert.equal(page.asks().length, 0, "the early wait of 10 s is still running");
  page.advance(10 * SECOND);
  assert.equal(page.asks().length, 1);
  await openedCarrier(page);
  assert.deepEqual(page.state().hellos.map((hello) => hello.attempt), [0, 1], "the attempt number goes on across the reconnect");
  assert.notEqual(page.transport, first);
});

test("a page that went Off stays Off on a new stream connection", async () => {
  const page = await askingPage();
  await openedCarrier(page);
  page.lane("LaneRefused", { laneReason: REFUSED.off });
  page.close();
  page.advance(250);
  await flush();
  page.socket.open();
  await flush();
  page.admit();
  page.offer();
  await flush();
  page.advance(60 * 60 * SECOND);
  assert.equal(page.asks().length, 0);
});

test("a tab that refuses the HELLO ends nothing, and counts a fallback so it cannot loop", async () => {
  const page = await askingPage();
  page.state().helloThrows = true;
  await openedCarrier(page);
  assert.equal(page.sentTagged(HELLO).length, 0);
  assert.equal(page.sentence(), "");
  page.advance(10 * SECOND);
  assert.equal(page.asks().length, 2, "asked again after the first wait");
});

test("ending the session closes the carrier and the page stops calling the tab", async () => {
  const { page, transport } = await datagramPage();
  page.advance(1);
  page.close();
  assert.equal(transport.isClosed, true);
  const calls = page.state().timers.length + page.state().datagrams.length;
  page.advance(10 * 60 * SECOND);
  assert.equal(page.state().timers.length + page.state().datagrams.length, calls);
});

// ---------------------------------------------------------------------------------------------
// The direct route through a handout (docs/superpowers/specs/2026-11-23-guest-route-handout-design.md §9).

// §3.3's vector: the guest's ticket, and the host's, which differs in its side byte.
const GUEST_TICKET =
  "UkRYLVJPVVRFLVRLVC8xAAKLsE4cG4Pd3zEfW83ffFDt48CAL0fseW4qExz0EpjZ83BxcnN0dXZ3eHl6e3x9" +
  "fn9QUVJTVFVWV1hZWltcXV5fT9CZzNR9eJPf6ewkQU7LDZtUICMqrTDZHEZb4zy-ZcQAAAGjGFxQAFKiGmuJ" +
  "ZfPG5r5PaWuSPbOEmtMVPpnGWhHKaFWZc0FknnjweUSFBs3zmF-fyKvQqR0IRqpHdHas6t19xXe70Qg";
const HOST_TICKET =
  "UkRYLVJPVVRFLVRLVC8xAAGLsE4cG4Pd3zEfW83ffFDt48CAL0fseW4qExz0EpjZ83BxcnN0dXZ3eHl6e3x9" +
  "fn9QUVJTVFVWV1hZWltcXV5fT9CZzNR9eJPf6ewkQU7LDZtUICMqrTDZHEZb4zy-ZcQAAAGjGFxQAHWkQb9b" +
  "npYy5Mih5V4AWesmYTA1cTLXvMbeLGv_mVf-O2clP5cwROxBQKCbydGv7_0lTq_xK3-pWsICqmX_ww8";
const TICKET_BYTES = [...Buffer.from(GUEST_TICKET, "base64url")];
const DIRECT = "203.0.113.7";
const HANDOUT = { v: 1, t: "handout", authority: DIRECT, ticket: GUEST_TICKET };
const NO_HANDOUT = { v: 1, t: "no-handout" };
const DIRECT_URL = `wss://${DIRECT}/g/LINK?side=guest`;
const PROTECTED_URL = "wss://splice.example/g/LINK?side=guest";
const FALLBACK = "Connecting directly didn't work, so this session uses the protected route.";
const INDICATOR = "Connected directly";
const SWITCH = "Use the protected route";
const MESSAGE_1 = [1];

/// A page on a relay that hands out the direct route, with the person's choice made at connect: "direct" by
/// default, so the page has asked for a handout and dialled nothing yet.
async function handoutPage({ route = "direct", ...options } = {}) {
  const page = await openPage({ carrier: false, handout: true, route: null, ...options });
  await page.choose(route);
  return page;
}

/// The newest handout ask answered with `status` and `body`.
async function answer(page, body = HANDOUT, status = 200) {
  page.desk.asks.at(-1).answer(status, body);
  await flush();
}

/// W1 while it can be seen: its line, inside a status region, which a screen reader reads out politely.
function fallbackLine(page) {
  const line = seen(page, (node) => node.textContent === FALLBACK);
  let region = line;
  while (region && region.attributes.role !== "status") region = region.parent;
  if (line) assert.ok(region, "the line is in a status region");
  return line;
}

const indicator = (page) => seen(page, (node) => node.textContent === INDICATOR);
const routeSwitch = (page) => seen(page, (node) => node.tag === "button" && node.textContent === SWITCH && !page.dialog()?.contains(node));
const pointerSent = (socket) => socket.sent.filter((bytes) => bytes[0] === POINTER).map((bytes) => bytes[3]);
const disconnect = (page) => page.click(page.find((node) => node.attributes["aria-label"] === "Disconnect"));

/// A direct session as the person sees it: a picture on show, input granted and keys offered.
async function showingDirect(page) {
  page.socket.open();
  page.admit();
  page.stream({ kind: STEP.Offer, offered: OFFERS.h264, offersSound: false, offersKeys: true });
  await flush();
  showFrame(page, 1, { key: true });
}

test("Connect directly asks the relay for a handout, then dials the direct machine with the ticket before message 1", async () => {
  const page = await handoutPage();
  assert.equal(page.desk.asks.length, 1);
  const [ask] = page.desk.asks;
  assert.equal(ask.url, "https://splice.example/g/LINK?side=handout");
  const { signal, ...init } = ask.init;
  assert.deepEqual(init, {
    method: "POST",
    headers: { "x-rdx-route": "1" },
    cache: "no-store",
    credentials: "omit",
    redirect: "error",
    referrerPolicy: "no-referrer",
  });
  assert.ok(signal instanceof AbortSignal, "the ask can be given up");
  assert.equal(page.sockets.length, 0, "nothing is dialled before the handout");
  await answer(page);
  assert.equal(page.socket.url, DIRECT_URL);
  assert.equal(page.socket.binaryType, "arraybuffer");
  page.socket.open();
  assert.deepEqual(page.socket.sent, [TICKET_BYTES, MESSAGE_1], "the ticket first, then message 1 at once");
  assert.equal(indicator(page), undefined, "not connected until the host answers");
  page.admit();
  page.offer();
  await flush();
  assert.equal(page.asks().length, 1, "the admitted direct session tries datagrams at the direct machine");
  assert.equal(indicator(page).attributes.role, "status", "and says it is connected directly");
  assert.ok(routeSwitch(page), "with the switch back beside it");
});

test("a direct attempt that fails falls back to the protected route with one line, and that session never tries datagrams", async () => {
  const opened = async (page) => {
    await answer(page);
    page.socket.open();
  };
  const causes = [
    ["a no-handout answer", (page) => answer(page, NO_HANDOUT)],
    ["an answer that is not 200", (page) => answer(page, HANDOUT, 503)],
    ["a handout with the host's ticket", (page) => answer(page, { ...HANDOUT, ticket: HOST_TICKET })],
    ["an ask that fails", async (page) => {
      page.desk.asks[0].fail();
      await flush();
    }],
    ["no answer in 7 s", async (page) => {
      page.advance(7 * SECOND - 1);
      await flush();
      assert.equal(page.sockets.length, 0, "not before 7 s");
      page.advance(1);
      await flush();
      assert.equal(page.desk.asks[0].init.signal.aborted, true, "the ask is given up");
    }],
    ["a direct socket the browser refuses to make", async (page) => {
      const Socket = globalThis.WebSocket;
      globalThis.WebSocket = class extends Socket {
        constructor(url) {
          if (url === DIRECT_URL) throw new SyntaxError("refused");
          super(url);
        }
      };
      try {
        await answer(page);
      } finally {
        globalThis.WebSocket = Socket;
      }
    }],
    ["a direct socket not open in 4 s", async (page) => {
      await answer(page);
      page.advance(4 * SECOND - 1);
      assert.equal(page.sockets.length, 1, "not before 4 s");
      page.advance(1);
    }],
    ...[4001, 4004, 4029, 1006].map((code) => [`a close with ${code} before the host's first message`, async (page) => {
      await opened(page);
      page.socket.onclose({ code });
    }]),
    ["nothing from the host in 8 s of the open", async (page) => {
      await opened(page);
      page.advance(8 * SECOND - 1);
      assert.equal(page.sockets.length, 1, "not before 8 s");
      page.advance(1);
    }],
  ];
  for (const [name, fail] of causes) {
    const page = await handoutPage();
    await fail(page);
    await flush();
    for (const socket of page.sockets.filter((made) => made.url === DIRECT_URL)) assert.equal(socket.isClosed, true, `${name}: the direct socket is closed`);
    assert.equal(page.socket.url, PROTECTED_URL, `${name}: the protected relay is dialled`);
    assert.equal(page.sockets.filter((made) => made.url === PROTECTED_URL).length, 1, `${name}: once`);
    assert.ok(fallbackLine(page), `${name}: and the page says so`);
    page.socket.open();
    assert.deepEqual(page.socket.sent, [MESSAGE_1], `${name}: a new message 1, with no ticket`);
    page.admit();
    page.offer();
    await flush();
    assert.equal(page.asks().length, 0, `${name}: a session on the protected route never asks for a carrier`);
    assert.equal(indicator(page), undefined, `${name}: nor says it is connected directly`);
    assert.equal(page.desk.asks.length, 1, `${name}: and direct is not tried again within the attempt`);
  }
});

test("billing's refusal on the direct socket ends the page there, with no fallback", async () => {
  const page = await handoutPage();
  await answer(page);
  page.socket.open();
  page.socket.onclose({ code: 4003 });
  page.advance(60 * SECOND);
  await flush();
  assert.notEqual(page.sentence(), "", "the page's sentence");
  assert.equal(page.sockets.length, 1, "nothing else is dialled");
  assert.equal(fallbackLine(page), undefined);
  assert.equal(page.desk.asks.length, 1);
});

test("a direct socket that opens while the page package still loads sends the ticket at once, and message 1 once the tab exists", async () => {
  const loading = deferred();
  const page = await handoutPage({ loads: () => loading.promise });
  await answer(page);
  page.socket.open();
  assert.deepEqual(page.socket.sent, [TICKET_BYTES], "the ticket goes on open");
  loading.release();
  await flush();
  assert.deepEqual(page.socket.sent, [TICKET_BYTES, MESSAGE_1], "message 1 as soon as the tab is there, after the ticket");
});

test("a host whose first message is the handshake's reply has answered: no fallback after it, and a close is the session's", async () => {
  const page = await handoutPage();
  await answer(page);
  page.socket.open();
  page.stream({ kind: STEP.Send, reply: () => new Uint8Array([9]) });
  assert.deepEqual(page.socket.sent.at(-1), [9], "the page answered the handshake");
  page.advance(8 * SECOND);
  assert.equal(page.sockets.length, 1, "the wait for the host's first message is over");
  page.close();
  assert.equal(fallbackLine(page), undefined, "no fallback");
  assert.equal(page.sockets.length, 1, "nothing is dialled in its place");
  assert.equal(page.sentence(), "Reconnecting…", "the page recovers, as from any dropped session");
  page.advance(250);
  await flush();
  assert.equal(page.desk.asks.length, 2, "with a new handout");
});

test("a direct attempt and its fallback are one recovery attempt", async () => {
  const page = await handoutPage();
  await answer(page);
  page.socket.open();
  page.admit();
  page.close();
  page.advance(250);
  await flush();
  assert.equal(page.desk.asks.length, 2, "the first recovery attempt asks");
  await answer(page);
  page.socket.open();
  page.socket.onclose({ code: 4004 });
  assert.equal(page.socket.url, PROTECTED_URL, "and falls back");
  page.advance(5 * SECOND);
  await flush();
  assert.deepEqual([page.desk.asks.length, page.sockets.length], [2, 3], "the fallback starts no recovery of its own");
  page.close();
  page.advance(SECOND - 1);
  await flush();
  assert.equal(page.desk.asks.length, 2, "the second attempt waits its second");
  page.advance(1);
  await flush();
  assert.equal(page.desk.asks.length, 3, "and comes: the fallback spent no attempt");
  await answer(page, NO_HANDOUT);
  page.close();
  for (const delay of [2 * SECOND, 4 * SECOND, 8 * SECOND]) {
    page.advance(delay);
    await flush();
    await answer(page, NO_HANDOUT);
    page.close();
  }
  page.advance(60 * SECOND);
  await flush();
  assert.equal(page.desk.asks.length, 6, "after five admitted recovery attempts the page stops");
  assert.equal(page.sentence(), "");
  assert.ok(page.dialog(), "exhausted admitted recovery offers a Reconnect card");
});

test("the fallback's line stays 10 s over the picture, comes again for a second fallback, and goes at once with the session", async () => {
  const page = await handoutPage();
  await answer(page, NO_HANDOUT);
  const first = fallbackLine(page);
  page.socket.open();
  page.admit();
  page.stream({ kind: STEP.Jpeg, width: 4, height: 3, frame: undefined, jpeg: () => new Uint8Array([0]) });
  await flush();
  assert.equal(page.canvas.width, 4, "a picture is on show");
  page.advance(5 * SECOND);
  assert.equal(fallbackLine(page), first, "the picture leaves it in place");
  page.close();
  page.advance(250);
  await flush();
  await answer(page, NO_HANDOUT);
  const second = fallbackLine(page);
  assert.ok(second, "a second fallback says so again");
  assert.notEqual(second, first, "as a new line, which the region announces anew");
  page.advance(10 * SECOND - 1);
  assert.equal(fallbackLine(page), second, "for 10 s from the second");
  page.advance(1);
  assert.equal(fallbackLine(page), undefined, "and then it goes");
  page.close();
  // The recovery's second try waits a second.
  page.advance(SECOND);
  await flush();
  assert.equal(page.desk.asks.length, 3);
  await answer(page, NO_HANDOUT);
  assert.ok(fallbackLine(page));
  disconnect(page);
  assert.equal(fallbackLine(page), undefined, "Disconnect takes it away at once");
  page.press("Reconnect");
  await flush();
  assert.equal(fallbackLine(page), undefined, "and it does not come back with Reconnect");

  const ended = await handoutPage();
  await answer(ended, NO_HANDOUT);
  ended.socket.onclose({ code: 4003 });
  assert.notEqual(ended.sentence(), "");
  assert.equal(fallbackLine(ended), undefined, "and so does the page's last sentence");
});

test("every reconnect on the direct route takes a new handout, and a close after the host's first message is the session's", async () => {
  const page = await handoutPage();
  await answer(page);
  page.socket.open();
  page.admit();
  assert.ok(indicator(page));
  page.close();
  assert.equal(fallbackLine(page), undefined, "no fallback once the host has answered");
  assert.equal(indicator(page), undefined, "and the indicator goes with the session");
  assert.equal(page.sentence(), "Reconnecting…");
  assert.equal(page.sockets.length, 1);
  page.advance(250);
  await flush();
  assert.equal(page.desk.asks.length, 2, "the recovery asks for a new handout");
  page.document.visibilityState = "hidden";
  page.document.dispatch("visibilitychange");
  page.document.visibilityState = "visible";
  page.document.dispatch("visibilitychange");
  page.advance(1000);
  assert.equal(page.desk.asks.length, 2, "a page shown again while the recovery asks starts no second attempt");
  await answer(page);
  assert.equal(page.sockets.length, 2, "and the one handout is dialled once");
  assert.equal(page.socket.url, DIRECT_URL);
  page.socket.open();
  page.admit();
  disconnect(page);
  assert.equal(indicator(page), undefined, "Disconnect takes the indicator away");
  page.press("Reconnect");
  await flush();
  assert.equal(page.desk.asks.length, 3, "and Reconnect asks for another");

  // A fallback keeps the choice: the protected session's recovery asks again.
  await answer(page, NO_HANDOUT);
  page.socket.open();
  page.admit();
  page.close();
  page.advance(250);
  await flush();
  assert.equal(page.desk.asks.length, 4);
});

test("Disconnect or leaving the page while it asks or dials leaves no session, line or timer behind", async () => {
  const asking = [
    ["Disconnect while asking", (page) => disconnect(page)],
    ["leaving the page while asking", (page) => page.window.dispatch("pagehide")],
  ];
  for (const [name, leave] of asking) {
    const page = await handoutPage();
    leave(page);
    assert.equal(page.desk.asks[0].init.signal.aborted, true, `${name}: the ask is given up`);
    await answer(page);
    page.advance(60 * SECOND);
    await flush();
    assert.equal(page.sockets.length, 0, `${name}: a late handout dials nothing`);
    assert.equal(fallbackLine(page), undefined, `${name}: and nothing is said`);
    assert.equal(page.desk.asks.length, 1, name);
  }
  const page = await handoutPage();
  await answer(page);
  disconnect(page);
  assert.equal(page.socket.isClosed, true, "Disconnect while dialling closes the direct socket");
  page.advance(60 * SECOND);
  await flush();
  assert.equal(page.sockets.length, 1, "and its wait for the open falls back to nothing");
  assert.equal(fallbackLine(page), undefined);
});

test("Connect directly in mid-session asks while the session goes on, then lets go of held input and moves to the direct machine", async () => {
  const page = await showingPage({ carrier: false, handout: true, keys: true });
  chunkedFrame(page, 2);
  chunkedFrame(page, 3);
  const protectedSocket = page.socket;
  page.c.dispatch("pointerdown", { clientX: 1, clientY: 1, pointerId: 7, isPrimary: true, pointerType: "mouse", button: 0, buttons: 1 });
  page.state().heldKeys.push(new Uint8Array([40, 1]));
  page.click(routeControl(page));
  page.press("Connect directly");
  await flush();
  assert.equal(page.desk.asks.length, 1, "a handout is asked for");
  assert.equal(protectedSocket.isClosed, false, "while the session goes on");
  assert.equal(page.sentence(), "");
  await answer(page);
  assert.deepEqual(pointerSent(protectedSocket), [1, 0], "the held button is let go on the protected socket");
  assert.deepEqual(protectedSocket.sent.filter((bytes) => bytes[0] === 40), [[40, 1]], "and the held key");
  assert.equal(protectedSocket.isClosed, true, "before it is closed");
  assert.equal(page.socket.url, DIRECT_URL);
  assert.equal(page.sentence(), "Reconnecting…");
  page.socket.open();
  assert.deepEqual(page.socket.sent, [TICKET_BYTES, MESSAGE_1]);
  page.admit();
  assert.ok(indicator(page));

  // A move whose direct attempt fails falls back as any does, still reconnecting.
  const failed = await showingPage({ carrier: false, handout: true });
  chunkedFrame(failed, 2);
  chunkedFrame(failed, 3);
  failed.click(routeControl(failed));
  failed.press("Connect directly");
  await flush();
  await answer(failed);
  failed.socket.open();
  failed.socket.onclose({ code: 4004 });
  assert.equal(failed.socket.url, PROTECTED_URL);
  assert.ok(fallbackLine(failed));
  assert.equal(failed.sentence(), "Reconnecting…");
});

test("a mid-session move with no handout keeps the session and says so; one whose session dropped meanwhile is the reconnect's", async () => {
  const page = await showingPage({ carrier: false, handout: true });
  chunkedFrame(page, 2);
  chunkedFrame(page, 3);
  page.click(routeControl(page));
  page.press("Connect directly");
  await flush();
  await answer(page, NO_HANDOUT);
  assert.equal(page.sockets.length, 1, "nothing else is dialled");
  assert.equal(page.socket.isClosed, false, "the session goes on");
  assert.ok(fallbackLine(page), "and the page says it stays on the protected route");
  page.close();
  page.advance(250);
  await flush();
  assert.equal(page.desk.asks.length, 2, "the choice stands: the reconnect asks for a handout");

  const dropped = await showingPage({ carrier: false, handout: true });
  chunkedFrame(dropped, 2);
  chunkedFrame(dropped, 3);
  dropped.click(routeControl(dropped));
  dropped.press("Connect directly");
  await flush();
  dropped.close();
  assert.equal(dropped.desk.asks[0].init.signal.aborted, true, "the move's ask goes with its session");
  dropped.advance(250);
  await flush();
  assert.equal(dropped.desk.asks.length, 2, "the reconnect asks its own");
  await answer(dropped);
  assert.equal(dropped.sockets.filter((made) => made.url === DIRECT_URL).length, 1, "and dials once");
});

test("the switch lets go of held input, leaves the direct machine for the protected route, and keeps it for the page load", async () => {
  const page = await handoutPage();
  await answer(page);
  await showingDirect(page);
  const direct = page.socket;
  page.c.dispatch("pointerdown", { clientX: 1, clientY: 1, pointerId: 7, isPrimary: true, pointerType: "mouse", button: 0, buttons: 1 });
  page.state().heldKeys.push(new Uint8Array([40, 1]));
  page.click(routeSwitch(page));
  assert.deepEqual(pointerSent(direct), [1, 0], "the held button is let go on the direct socket");
  assert.deepEqual(direct.sent.filter((bytes) => bytes[0] === 40), [[40, 1]], "and the held key");
  assert.equal(direct.isClosed, true, "before it is closed");
  assert.equal(indicator(page), undefined);
  assert.equal(routeSwitch(page), undefined);
  assert.equal(page.socket.url, PROTECTED_URL);
  assert.equal(page.sentence(), "Reconnecting…");
  await flush();
  page.socket.open();
  assert.deepEqual(page.socket.sent, [MESSAGE_1]);
  page.admit();
  page.offer();
  await flush();
  assert.equal(page.asks().length, 0, "the protected session tries no datagrams");
  page.close();
  page.advance(250);
  await flush();
  assert.equal(page.desk.asks.length, 1, "and its reconnect asks for no handout");
  assert.equal(page.socket.url, PROTECTED_URL);
});

test("L4 datagram input routes pointer/motion/wheel/keys over carrier, drains nextStreamInput before SILENT, and flushes takeInputFallback on silent/ended", async () => {
  const { createDatagramCounts, createLane } = await import("../../page/datagram.js");
  const { createKeys } = await import("../../page/keys.js");
  const { createPointer } = await import("../../page/pointer.js");

  let clock = 1000;
  const timers = [];
  const origSetTimeout = globalThis.setTimeout;
  const origClearTimeout = globalThis.clearTimeout;
  const origPerf = globalThis.performance;
  const origDoc = globalThis.document;
  const origWin = globalThis.window;
  const origWs = globalThis.WebSocket;

  const streamSent = [];
  const dgSent = [];
  const timerCalls = [];
  let canSendDg = true;
  let heldKeys = [];
  let fallbackQueue = [];

  const makeStep = ({ replies = [], streamInputs = [], stream, wakeAt } = {}) => {
    const r = [...replies];
    const s = [...streamInputs];
    let st = stream;
    const step = {
      freed: false,
      nextReply: () => r.shift(),
      nextFrame: () => undefined,
      nextSound: () => undefined,
      nextStreamInput: () => s.shift(),
      stream: () => {
        const out = st;
        st = undefined;
        return out;
      },
      wakeAt,
      free() {
        step.freed = true;
      },
    };
    return step;
  };

  const createdSteps = [];
  const track = (step) => {
    createdSteps.push(step);
    return step;
  };

  const tab = {
    offersPointer: () => true,
    canSendDatagramInput: () => canSendDg,
    datagramHelloWebRtc: () => new Uint8Array([21, 1, 0, 3]),
    datagramSilent: (reason) => new Uint8Array([24, 0, reason]),
    datagram: () => track(makeStep()),
    datagramTimer(nowUs) {
      timerCalls.push(nowUs);
      return track(makeStep({ replies: [new Uint8Array([0x21, 99])] }));
    },
    datagramEnd: () => track(makeStep({
      streamInputs: [new Uint8Array([0x90, 1]), new Uint8Array([0x90, 2])],
      stream: new Uint8Array([24, 0, 2]),
    })),
    datagramPointerButtons: (x, y, buttons, nowUs) => track(
      canSendDg
        ? makeStep({ replies: [new Uint8Array([0x21, 1, x & 0xff, y & 0xff, buttons])], wakeAt: nowUs + 4000 })
        : makeStep({ streamInputs: [new Uint8Array([0x02, x & 0xff, y & 0xff, buttons])] }),
    ),
    datagramMotion: (dx, dy, buttons, nowUs) => track(
      makeStep({ replies: [new Uint8Array([0x21, 2, dx & 0xff, dy & 0xff, buttons])], wakeAt: nowUs + 4000 }),
    ),
    datagramWheel: (dx, dy, nowUs) => track(
      makeStep({ replies: [new Uint8Array([0x21, 3, dx & 0xff, dy & 0xff])], wakeAt: nowUs + 4000 }),
    ),
    datagramKey: (code, down, _repeat, nowUs) => {
      if (code === "AudioVolumeUp") return undefined;
      if (down) heldKeys.push(code);
      else heldKeys = heldKeys.filter((k) => k !== code);
      return track(makeStep({ replies: [new Uint8Array([0x21, 4, down ? 1 : 0])], wakeAt: nowUs + 5000 }));
    },
    datagramReleaseKey: () => {
      const next = heldKeys.shift();
      if (!next) return undefined;
      return track(makeStep({ replies: [new Uint8Array([0x21, 5])] }));
    },
    datagramReleaseOrdinaryKey: () => {
      const idx = heldKeys.findIndex((k) => !k.startsWith("Meta"));
      if (idx < 0) return undefined;
      heldKeys.splice(idx, 1);
      return track(makeStep({ replies: [new Uint8Array([0x21, 6])] }));
    },
    takeInputFallback: () => fallbackQueue.shift(),
  };

  const listeners = () => {
    const map = {};
    return {
      addEventListener: (t, fn) => (map[t] ??= []).push(fn),
      dispatch(t, ev = {}) {
        const e = { type: t, defaultPrevented: false, isStopped: false, preventDefault() { e.defaultPrevented = true; }, stopPropagation() { e.isStopped = true; }, ...ev };
        for (const fn of map[t] ?? []) fn(e);
        return e;
      },
    };
  };

  try {
    globalThis.setTimeout = (cb, ms = 0) => {
      const t = { cb, at: clock + ms };
      timers.push(t);
      return t;
    };
    globalThis.clearTimeout = (t) => {
      const i = timers.indexOf(t);
      if (i >= 0) timers.splice(i, 1);
    };
    Object.defineProperty(globalThis, "performance", { value: { now: () => clock }, configurable: true, writable: true });
    const document = Object.assign(listeners(), { visibilityState: "visible", activeElement: null, fullscreenElement: null, pointerLockElement: null, exitPointerLock() {} });
    const window = listeners();
    const canvas = Object.assign(listeners(), {
      width: 100,
      height: 100,
      tabIndex: 0,
      focus() { document.activeElement = canvas; },
      getBoundingClientRect: () => ({ left: 0, top: 0, width: 100, height: 100 }),
      setPointerCapture() {},
    });
    document.activeElement = canvas;
    globalThis.document = document;
    globalThis.window = window;
    globalThis.WebSocket = { OPEN: 1 };

    const advance = (ms) => {
      const until = clock + ms;
      for (;;) {
        const next = timers.filter((t) => t.at <= until).sort((a, b) => a.at - b.at)[0];
        if (!next) break;
        timers.splice(timers.indexOf(next), 1);
        clock = next.at;
        next.cb();
      }
      clock = until;
    };

    const socket = { readyState: 1, bufferedAmount: 0, send: (bytes) => streamSent.push([...bytes]) };
    const lane = createLane({
      counts: createDatagramCounts(),
      mayTry: () => false,
      hasVideo: () => true,
      isAdmitted: () => true,
      isOver: () => false,
      now: () => clock,
      send: (bytes) => {
        if (typeof bytes !== "string") streamSent.push([...bytes]);
      },
      tab: () => tab,
      video: () => {},
      sound: () => {},
      received: () => {},
      leftStream: () => {},
      backOnStream: () => {},
      isRig: false,
    });
    const session = { tab, socket, lane, isGranted: true, offersKeys: true, retired: false };
    const dc = {
      readyState: "open",
      onmessage: null,
      send: (bytes) => dgSent.push([...bytes]),
      close() { this.readyState = "closed"; },
    };

    lane.attachWebRtcChannel(dc);
    lane.answered();
    lane.switched();
    assert.equal(lane.canSendInput(), true);
    dgSent.length = 0;
    timerCalls.length = 0;

    const pointer = createPointer({
      canvas,
      current: () => session,
      isOver: () => false,
      isShowing: () => true,
      maxMotion: () => 16384,
      maxWheel: () => 4096,
      hasLocalCursor: () => false,
    });
    const keys = createKeys({
      canvas,
      current: () => session,
      isOver: () => false,
      isShowing: () => true,
    });

    // Even with a huge TCP WebSocket backlog (> 2048 B), active datagram input sends immediately over carrier!
    socket.bufferedAmount = 8192;
    const streamBefore = streamSent.length;
    canvas.dispatch("pointerrawupdate", { isPrimary: true, clientX: 25, clientY: 50, buttons: 0 });
    const mappedKey = canvas.dispatch("keydown", { code: "KeyA", repeat: false });
    const unmappedKey = canvas.dispatch("keydown", { code: "AudioVolumeUp", repeat: false });
    assert.equal(mappedKey.defaultPrevented, true);
    assert.equal(unmappedKey.defaultPrevented, false, "unmapped key returning undefined stays the browser's");
    assert.equal(streamSent.length, streamBefore, "zero bytes went to blocked TCP stream while datagram input active");
    assert.deepEqual(dgSent, [[0x21, 1, 25, 50, 0], [0x21, 4, 1]]);

    // Input step wakeAt (+4 ms) triggers datagramTimer for proactive repeat.
    advance(4);
    assert.equal(timerCalls.length, 1);
    assert.deepEqual(dgSent.at(-1), [0x21, 99]);

    // After 8 ms pointer pacing interval, wheel and relative motion also bypass blocked TCP WS over datagrams.
    advance(4);
    canvas.dispatch("wheel", { deltaX: 0, deltaY: 10, deltaMode: 0 });
    assert.deepEqual(dgSent.at(-1), [0x21, 3, 0, 10]);

    pointer.setRelativeMode(true);
    canvas.dispatch("pointerdown", { isPrimary: true, clientX: 25, clientY: 50, pointerId: 1, pointerType: "mouse", button: 2, buttons: 2 });
    advance(8);
    canvas.dispatch("pointerrawupdate", { isPrimary: true, movementX: 7, movementY: -3, buttons: 2 });
    assert.deepEqual(dgSent.at(-1), [0x21, 2, 7, 253, 2]);
    canvas.dispatch("pointerup", { isPrimary: true, clientX: 25, clientY: 50, pointerId: 1, pointerType: "mouse", button: 2, buttons: 0 });
    assert.deepEqual(dgSent.at(-1), [0x21, 2, 0, 0, 0]);
    pointer.setRelativeMode(false);

    // Mac Command keyup releases ordinary keys first (datagramReleaseOrdinaryKey) before Meta up.
    canvas.dispatch("keydown", { code: "MetaLeft", repeat: false });
    const beforeMetaUp = dgSent.length;
    canvas.dispatch("keyup", { code: "MetaLeft", repeat: false });
    assert.deepEqual(dgSent.slice(beforeMetaUp), [[0x21, 6], [0x21, 4, 0]]);

    // Re-press KeyA and verify blur releases held key via datagramReleaseKey.
    canvas.dispatch("keydown", { code: "KeyA", repeat: false });
    window.dispatch("blur");
    assert.deepEqual(dgSent.at(-1), [0x21, 5]);
    assert.equal(streamSent.length, streamBefore, "all active datagram inputs stayed off TCP stream");

    // flush(step) on an incoming datagram that returns BOTH nextStreamInput and stream (SILENT)
    // must send nextStreamInput strictly BEFORE SILENT to preserve Noise nonce order.
    tab.datagram = () => track(makeStep({
      streamInputs: [new Uint8Array([0x91, 1]), new Uint8Array([0x91, 2])],
      stream: new Uint8Array([24, 0, 1]),
    }));
    const beforeFlushSilent = streamSent.length;
    dc.onmessage({ data: new Uint8Array([1, 2, 3]).buffer });
    assert.deepEqual(
      streamSent.slice(beforeFlushSilent),
      [[0x91, 1], [0x91, 2], [24, 0, 1]],
      "flush drains nextStreamInput strictly before SILENT",
    );

    // Carrier drop sends SILENT (when not already sent) and drains takeInputFallback() onto WebSocket in order.
    lane.ended(true);
    const dcDrop = { readyState: "open", onmessage: null, send() {}, close() { this.readyState = "closed"; } };
    lane.attachWebRtcChannel(dcDrop);
    lane.answered();
    lane.switched();
    fallbackQueue = [new Uint8Array([0x80, 1]), new Uint8Array([0x80, 2])];
    const beforeDrop = streamSent.length;
    lane.detachWebRtcChannel(dcDrop);
    assert.deepEqual(streamSent.slice(beforeDrop), [[24, 0, 2], [0x80, 1], [0x80, 2]], "SILENT followed by takeInputFallback");

    // LaneEnded also drains any remaining takeInputFallback().
    fallbackQueue = [new Uint8Array([0x80, 3])];
    const beforeEnded = streamSent.length;
    lane.ended(true);
    assert.deepEqual(streamSent.slice(beforeEnded), [[0x80, 3]]);

    // Inactive datagrams fall back silently to stream via nextStreamInput().
    canSendDg = false;
    socket.bufferedAmount = 0;
    const beforeFallback = streamSent.length;
    canvas.dispatch("pointerdown", { isPrimary: true, clientX: 10, clientY: 20, pointerId: 1, pointerType: "mouse", button: 0, buttons: 1 });
    assert.deepEqual(streamSent.slice(beforeFallback), [[0x02, 10, 20, 1]]);

    // datagramEnd() during Hello phase drains nextStreamInput() strictly BEFORE SILENT (Noise nonce order!).
    const dc2 = { readyState: "open", onmessage: null, send() {}, close() { this.readyState = "closed"; } };
    lane.attachWebRtcChannel(dc2); // phase = "hello"
    const beforeEndHello = streamSent.length;
    lane.detachWebRtcChannel(dc2); // calls endHello() -> datagramEnd()
    assert.deepEqual(
      streamSent.slice(beforeEndHello),
      [[0x90, 1], [0x90, 2], [24, 0, 2]],
      "endHello drains nextStreamInput strictly before SILENT to preserve Noise nonce order",
    );

    assert.ok(createdSteps.every((s) => s.freed), "every DatagramStep is freed");
    pointer.reset();
    keys.letGo(session);
    lane.close();
  } finally {
    globalThis.setTimeout = origSetTimeout;
    globalThis.clearTimeout = origClearTimeout;
    Object.defineProperty(globalThis, "performance", { value: origPerf, configurable: true, writable: true });
    globalThis.document = origDoc;
    globalThis.window = origWin;
    globalThis.WebSocket = origWs;
  }
});

test("C1: flush sends stream_inputs and SILENT strictly before video() callbacks that seal new Noise messages", async () => {
  const { createDatagramCounts, createLane } = await import("../../page/datagram.js");

  let nextNonce = 0;
  const seal = (tag) => new Uint8Array([nextNonce++, tag]);
  const sentOrder = [];
  const framesFreed = [];

  const tab = {
    datagramHelloWebRtc: () => seal(21),
    datagramTimer: () => ({
      nextReply: () => undefined,
      nextFrame: () => undefined,
      nextSound: () => undefined,
      nextStreamInput: () => undefined,
      stream: () => undefined,
      wakeAt: undefined,
      free() {},
    }),
    datagram() {
      // Rust `lane_output` seals `stream_inputs` first, then `SILENT`, BEFORE returning DatagramStep.
      const input1 = seal(0x91); // nonce N
      const input2 = seal(0x92); // nonce N+1
      const silent = seal(24);   // nonce N+2
      const frames = [{ frame: 7, freed: false, free() { this.freed = true; framesFreed.push(this); } }];
      const inputs = [input1, input2];
      let st = silent;
      return {
        nextReply: () => undefined,
        nextFrame: () => frames.shift(),
        nextSound: () => undefined,
        nextStreamInput: () => inputs.shift(),
        stream() {
          const out = st;
          st = undefined;
          return out;
        },
        wakeAt: undefined,
        free() {},
      };
    },
    takeInputFallback: () => undefined,
  };

  let lane;
  lane = createLane({
    counts: createDatagramCounts(),
    mayTry: () => false,
    hasVideo: () => true,
    isAdmitted: () => true,
    isOver: () => false,
    now: () => 1000,
    send: (bytes) => {
      if (bytes instanceof Uint8Array) sentOrder.push([...bytes]);
    },
    tab: () => tab,
    video: (frame) => {
      // Main-thread createVideo synchronously seals & sends Shown (nonce N+3) on push().
      assert.equal(frame.frame, 7);
      sentOrder.push([...seal(7)]);
    },
    sound: () => {},
    received: () => {},
    leftStream: () => {},
    backOnStream: () => {},
    isRig: false,
  });

  const dc = { readyState: "open", onmessage: null, send() {}, close() { this.readyState = "closed"; } };
  lane.attachWebRtcChannel(dc);
  lane.answered();
  lane.switched();
  const baseCount = sentOrder.length;

  dc.onmessage({ data: new Uint8Array([1, 2, 3]).buffer });

  const after = sentOrder.slice(baseCount);
  assert.deepEqual(
    after.map((msg) => msg[1]),
    [0x91, 0x92, 24, 7],
    "stream_inputs and SILENT must be sent before video() seals Shown",
  );
  assert.deepEqual(
    after.map((msg) => msg[0]),
    after.map((_, idx) => after[0][0] + idx),
    "Noise nonces sent on the WebSocket must be strictly monotonic",
  );
  assert.equal(framesFreed.length, 1);
  assert.equal(framesFreed[0].freed, true);
  lane.close();
});

test("H31: sendInput catches WASM throws without breaking pointer button state, and opened() failure never wedges opening phase", async () => {
  const { createDatagramCounts, createLane } = await import("../../page/datagram.js");
  const { createPointer } = await import("../../page/pointer.js");

  const origWebTransport = globalThis.WebTransport;
  const origConsoleError = console.error;
  const origDoc = globalThis.document;
  const origWin = globalThis.window;
  const origWs = globalThis.WebSocket;
  const origPerf = globalThis.performance;

  const streamSent = [];
  let clock = 1000;
  try {
    console.error = () => {};
    Object.defineProperty(globalThis, "performance", { value: { now: () => clock }, configurable: true, writable: true });
    globalThis.WebSocket = { OPEN: 1 };

    // Part A: sendInput throwing inside WASM falls back cleanly and never skips `held = next` in pointer.js.
    const listeners = () => {
      const map = {};
      return {
        addEventListener: (t, fn) => (map[t] ??= []).push(fn),
        dispatch(t, ev = {}) {
          const e = { type: t, defaultPrevented: false, preventDefault() { e.defaultPrevented = true; }, stopPropagation() {}, ...ev };
          for (const fn of map[t] ?? []) fn(e);
          return e;
        },
      };
    };
    const document = Object.assign(listeners(), { visibilityState: "visible", activeElement: null, fullscreenElement: null, pointerLockElement: null, exitPointerLock() {} });
    const window = listeners();
    const canvas = Object.assign(listeners(), {
      width: 100,
      height: 100,
      tabIndex: 0,
      focus() { document.activeElement = canvas; },
      getBoundingClientRect: () => ({ left: 0, top: 0, width: 100, height: 100 }),
      setPointerCapture() {},
    });
    document.activeElement = canvas;
    globalThis.document = document;
    globalThis.window = window;

    let throwOnInput = true;
    const streamButtons = [];
    const tab = {
      offersPointer: () => true,
      canSendDatagramInput: () => throwOnInput,
      datagramHelloWebRtc: () => new Uint8Array([21, 1, 0, 3]),
      datagramSilent: (reason) => new Uint8Array([24, 0, reason]),
      datagramTimer: () => ({ nextReply: () => undefined, nextFrame: () => undefined, nextSound: () => undefined, nextStreamInput: () => undefined, stream: () => undefined, wakeAt: undefined, free() {} }),
      datagramPointerButtons(x, y, buttons) {
        if (throwOnInput) throw new Error("wasm refused");
        streamButtons.push({ x, y, buttons });
        const inputs = [new Uint8Array([2, x, y, buttons])];
        return {
          nextReply: () => undefined,
          nextFrame: () => undefined,
          nextSound: () => undefined,
          nextStreamInput: () => inputs.shift(),
          stream: () => undefined,
          wakeAt: undefined,
          free() {},
        };
      },
      takeInputFallback: () => undefined,
    };
    const socket = { readyState: 1, bufferedAmount: 0, send: (bytes) => streamSent.push([...bytes]) };
    const lane = createLane({
      counts: createDatagramCounts(),
      mayTry: () => false,
      hasVideo: () => true,
      isAdmitted: () => true,
      isOver: () => false,
      now: () => clock,
      send: (bytes) => { if (bytes instanceof Uint8Array) streamSent.push([...bytes]); },
      tab: () => tab,
      video: () => {},
      sound: () => {},
      received: () => {},
      leftStream: () => {},
      backOnStream: () => {},
      isRig: false,
    });
    const dc = { readyState: "open", onmessage: null, send() {}, close() { this.readyState = "closed"; } };
    lane.attachWebRtcChannel(dc);
    lane.answered();
    lane.switched();
    const session = { tab, socket, lane, isGranted: true, offersKeys: true, retired: false };
    const pointer = createPointer({
      canvas,
      current: () => session,
      isOver: () => false,
      isShowing: () => true,
      maxMotion: () => 16384,
      maxWheel: () => 4096,
      hasLocalCursor: () => false,
    });

    // pointerdown hits throwing datagramPointerButtons -> caught, carrier closed, SILENT sent, AND `held` updated to 1!
    assert.doesNotThrow(() => {
      canvas.dispatch("pointerdown", { isPrimary: true, clientX: 10, clientY: 20, pointerId: 1, pointerType: "mouse", button: 0, buttons: 1 });
    });
    assert.equal(dc.readyState, "closed", "throwing sendInput closes carrier cleanly");
    assert.equal(lane.canSendInput(), false);
    // pointerup now sees `held === 1` -> next = 0 differs from held -> sends release on stream!
    throwOnInput = false;
    canvas.dispatch("pointerup", { isPrimary: true, clientX: 10, clientY: 20, pointerId: 1, pointerType: "mouse", button: 0, buttons: 0 });
    assert.deepEqual(streamButtons, [{ x: 10, y: 20, buttons: 0 }], "held button state stayed in sync after throw");
    pointer.reset();
    lane.close();

    // Part B: opened() throwing in getReader() aborts cleanly out of "opening" and counts a fallback.
    let wtClosed = false;
    globalThis.WebTransport = class BrokenWt {
      constructor() {
        this.ready = Promise.resolve();
        this.closed = new Promise(() => {});
        this.datagrams = {
          maxDatagramSize: 1200,
          writable: { getWriter: () => ({ write: () => Promise.resolve() }) },
          readable: { getReader() { throw new TypeError("reader locked"); } },
        };
      }
      close() { wtClosed = true; }
    };
    const counts = createDatagramCounts();
    const wtLane = createLane({
      counts,
      mayTry: () => true,
      hasVideo: () => true,
      isAdmitted: () => true,
      isOver: () => false,
      now: () => clock,
      send() {},
      tab: () => tab,
      video: () => {},
      sound: () => {},
      received: () => {},
      leftStream: () => {},
      backOnStream: () => {},
      isRig: false,
    });
    wtLane.consider();
    wtLane.text(JSON.stringify({
      v: 1,
      t: "carrier",
      carrier: "wt",
      url: "https://relay.example.test/l",
      token: "A".repeat(43),
      max: 1148,
    }));
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(wtClosed, true, "broken transport is closed");
    assert.equal(wtLane.stats().phase, "stream", "must not remain wedged in opening phase");
    assert.equal(counts.fallbacks, 1, "counts one fallback so retry schedule can proceed");
    wtLane.close();
  } finally {
    globalThis.WebTransport = origWebTransport;
    console.error = origConsoleError;
    globalThis.document = origDoc;
    globalThis.window = origWin;
    globalThis.WebSocket = origWs;
    Object.defineProperty(globalThis, "performance", { value: origPerf, configurable: true, writable: true });
  }
});
