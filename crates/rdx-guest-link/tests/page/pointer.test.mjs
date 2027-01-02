// The picture's pointer (page/pointer.js) with the browser, the session and the page package stood
// in for: what the host is told, in the order it is told, for a press, a drag under the pointer
// lock, an Esc, a blur and the wheel. The clock is a fake that moves only when a test says.
import assert from "node:assert/strict";
import { test } from "node:test";

import { createCursor, createPointer } from "../../page/pointer.js";
import { createKeys } from "../../page/keys.js";

const MAX_MOTION = 16384;
const MAX_WHEEL = 4096;
const PRIMARY = 1;
const SECONDARY = 2;
const MIDDLE = 4;
// Chromium refuses a lock for this long after the person's Esc.
const LOCK_PAUSE_MS = 1250;
const flush = () => new Promise((resolve) => setImmediate(resolve));

function listeners() {
  const heard = {};
  return {
    heard,
    addEventListener: (type, listener) => (heard[type] ??= []).push(listener),
    dispatch(type, event = {}) {
      const sent = { type, preventDefault() { sent.isPrevented = true; }, isPrevented: false, ...event };
      (heard[type] ?? []).forEach((listener) => listener(sent));
      return sent;
    },
  };
}

/// A session whose tab seals and refuses as the page package's does: a host that did not offer the
/// pointer is told the primary button alone, in tag 2, and takes no movement or wheel at all.
/// `told` is what the host is sent, in the order it was sealed, and every sealed message must have
/// been sent: the host opens them in order, so one sealed and held back would end the session.
function rig({ offers = true, isGranted = true, isShowing = true, relativeMode = false, localCursor = false, pictureSize } = {}) {
  const clock = { t: 0 };
  const timers = [];
  const told = [];
  const sent = [];
  const locks = [];
  const lockAnswers = [];
  let isLocalCursor = localCursor;
  const document = Object.assign(listeners(), { visibilityState: "visible", pointerLockElement: null, exits: 0, notified: 0 });
  const window = listeners();
  const canvas = Object.assign(listeners(), {
    width: 1000,
    height: 500,
    captured: [],
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 1000, height: 500 }),
    setPointerCapture: (id) => canvas.captured.push(id),
    requestPointerLock(options) {
      locks.push(options);
      return lockAnswers.shift()?.() ?? Promise.resolve();
    },
  });
  document.exitPointerLock = () => {
    document.exits += 1;
    document.pointerLockElement = null;
  };
  const seal = (entry) => {
    told.push(entry);
    return [told.length];
  };
  const tab = {
    offersPointer: () => offers,
    pointerButtons(x, y, buttons) {
      assert.equal(buttons & ~0x07, 0, "a bit that is no button");
      return seal(offers ? ["buttons", x, y, buttons] : ["tag2", x, y, (buttons & PRIMARY) === PRIMARY]);
    },
    motion(dx, dy, buttons) {
      assert.ok(offers, "a movement sent to a host that did not offer it");
      assert.ok(Math.abs(dx) <= MAX_MOTION && Math.abs(dy) <= MAX_MOTION, `a movement past its bound: ${dx}, ${dy}`);
      assert.ok(Number.isInteger(dx) && Number.isInteger(dy) && !Object.is(dx, -0) && !Object.is(dy, -0));
      assert.equal(buttons & ~0x07, 0, "a bit that is no button");
      return seal(["motion", dx, dy, buttons]);
    },
    wheel(dx, dy) {
      assert.ok(offers, "a wheel sent to a host that did not offer it");
      assert.ok(Math.abs(dx) <= MAX_WHEEL && Math.abs(dy) <= MAX_WHEEL, `a wheel past its bound: ${dx}, ${dy}`);
      assert.ok(Number.isInteger(dx) && Number.isInteger(dy) && !Object.is(dx, -0) && !Object.is(dy, -0));
      return seal(["wheel", dx, dy]);
    },
  };
  const socket = { readyState: 1, bufferedAmount: 0, send: (bytes) => sent.push(bytes) };
  const session = { isGranted, tab, socket };
  Object.assign(globalThis, {
    document,
    window,
    WebSocket: { OPEN: 1 },
    setTimeout(callback, ms = 0) {
      const timer = { callback, at: clock.t + ms };
      timers.push(timer);
      return timer;
    },
    clearTimeout(timer) {
      const at = timers.indexOf(timer);
      if (at >= 0) timers.splice(at, 1);
    },
  });
  Object.defineProperty(globalThis, "performance", { value: { now: () => clock.t }, configurable: true, writable: true });
  const pointer = createPointer({
    canvas,
    pictureSize,
    current: () => session,
    isOver: () => false,
    isShowing: () => isShowing,
    maxMotion: () => MAX_MOTION,
    maxWheel: () => MAX_WHEEL,
    hasLocalCursor: () => isLocalCursor,
  });
  if (relativeMode) pointer.setRelativeMode(true);
  const lock = {
    /// The browser grants the lock the page asked for.
    grant() {
      document.pointerLockElement = canvas;
      document.dispatch("pointerlockchange");
    },
    /// The person's Esc: the lock ends and the page is not asked.
    esc() {
      document.pointerLockElement = null;
      document.dispatch("pointerlockchange");
    },
    /// The pointerlockchange the browser raises, after the fact, for a lock the page exited.
    settle() {
      for (; document.notified < document.exits; document.notified += 1) document.dispatch("pointerlockchange");
    },
  };
  return {
    pointer,
    canvas,
    document,
    window,
    session,
    socket,
    locks,
    lockAnswers,
    lock,
    timers,
    setLocalCursor(active) {
      isLocalCursor = active;
    },
    /// Every sealed message was sent, and in that order.
    told() {
      assert.equal(sent.length, told.length, "every message that was sealed was sent");
      return told;
    },
    /// An event on the picture: a mouse at (10, 20) unless the test says otherwise.
    event(type, extra = {}) {
      return canvas.dispatch(type, { clientX: 10, clientY: 20, pointerId: 7, isPrimary: true, pointerType: "mouse", buttons: 0, button: -1, movementX: 0, movementY: 0, ...extra });
    },
    /// The press of a button, with the DOM's `buttons` as it stands after it.
    down(button, buttons, extra = {}) {
      return this.event("pointerdown", { button, buttons, ...extra });
    },
    up(button, buttons, extra = {}) {
      return this.event("pointerup", { button, buttons, ...extra });
    },
    move(movementX, movementY = 0, extra = {}) {
      return this.event("pointermove", { movementX, movementY, ...extra });
    },
    /// A move as the browser reports it at once, before it batches it into the next frame's pointermove.
    raw(movementX, movementY = 0, extra = {}) {
      return this.event("pointerrawupdate", { movementX, movementY, ...extra });
    },
    wheel(deltaY, extra = {}) {
      return canvas.dispatch("wheel", { deltaX: 0, deltaY, deltaMode: 0, ctrlKey: false, ...extra });
    },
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
  };
}

/// A right-drag under the lock, begun, granted, and past the post-lock settle window (with relative mode opted in).
function rightDrag(options) {
  const page = rig({ relativeMode: true, ...options });
  page.down(2, SECONDARY);
  page.lock.grant();
  page.move(0, 0, { buttons: SECONDARY });
  page.advance(101);
  return page;
}

/// A relative right-drag whose lock has not settled yet (tests button-change raw-move makeUp without crossing a lock boundary).
function unlockedRightDrag(options) {
  const page = rig({ relativeMode: true, ...options });
  page.down(2, SECONDARY);
  return page;
}

test("ordinary desktop right- and middle-drags stay in absolute mode and never request pointer lock unless opted in", () => {
  const page = rig();
  const right = page.down(2, SECONDARY, { clientX: 10, clientY: 20 });
  page.move(0, 0, { clientX: 40, clientY: 50, buttons: SECONDARY });
  page.advance(8);
  page.up(2, 0, { clientX: 40, clientY: 50 });
  const middle = page.down(1, MIDDLE, { clientX: 60, clientY: 70 });
  page.move(0, 0, { clientX: 80, clientY: 90, buttons: MIDDLE });
  page.advance(8);
  page.up(1, 0, { clientX: 80, clientY: 90 });
  assert.deepEqual(page.locks, [], "ordinary desktop drags never flash the pointer-lock banner");
  assert.equal(right.isPrevented, false);
  assert.equal(middle.isPrevented, true, "middle press still prevents browser autoscroll");
  assert.deepEqual(page.told(), [
    ["buttons", 10, 20, SECONDARY],
    ["buttons", 40, 50, SECONDARY],
    ["buttons", 40, 50, 0],
    ["buttons", 60, 70, MIDDLE],
    ["buttons", 80, 90, MIDDLE],
    ["buttons", 80, 90, 0],
  ]);
});

test("when relative mode is opted in, a right or middle press goes absolute at once and asks for the lock; the left button, touch, a pen, a view-only guest and an old host never do", () => {
  const cases = [
    { name: "right", press: [2, SECONDARY], told: [["buttons", 10, 20, SECONDARY]], asks: 1 },
    { name: "middle", press: [1, MIDDLE], told: [["buttons", 10, 20, MIDDLE]], asks: 1, isPrevented: true },
    { name: "left", press: [0, PRIMARY], told: [["buttons", 10, 20, PRIMARY]], asks: 0 },
    { name: "a pen's barrel button", press: [2, SECONDARY], extra: { pointerType: "pen" }, told: [["buttons", 10, 20, SECONDARY]], asks: 0 },
    { name: "touch", press: [0, PRIMARY], extra: { pointerType: "touch" }, told: [["buttons", 10, 20, PRIMARY]], asks: 0 },
    { name: "a view-only guest", press: [2, SECONDARY], options: { isGranted: false }, told: [], asks: 0 },
    { name: "a host that did not offer", press: [2, SECONDARY], options: { offers: false }, told: [["tag2", 10, 20, false]], asks: 0 },
    { name: "a picture not yet shown", press: [2, SECONDARY], options: { isShowing: false }, told: [["buttons", 10, 20, SECONDARY]], asks: 0 },
  ];
  for (const { name, press, extra, options, told, asks, isPrevented = false } of cases) {
    const page = rig({ relativeMode: true, ...options });
    const event = page.down(...press, extra);
    assert.deepEqual(page.told(), told, name);
    assert.deepEqual(page.locks, asks === 1 ? [undefined] : [], name);
    assert.equal(event.isPrevented, isPrevented, `${name}: only a middle press is kept from the browser's autoscroll`);
  }
});

test("turning relative mode off mid-drag releases held buttons and exits pointer lock", () => {
  const page = rightDrag();
  page.move(5, 0, { buttons: SECONDARY });
  page.advance(1);
  page.move(3, 0, { buttons: SECONDARY });
  page.pointer.setRelativeMode(false);
  assert.deepEqual(page.told().slice(1), [["motion", 5, 0, SECONDARY], ["motion", 3, 0, SECONDARY], ["motion", 0, 0, 0]]);
  assert.equal(page.document.exits, 1);
  assert.equal(page.pointer.isRelativeMode(), false);
});

test("with local OS cursor active, absolute moves coalesce at 16 ms while relative mode stays at 8 ms", () => {
  const page = rig({ localCursor: true, relativeMode: true });
  page.raw(0, 0, { clientX: 10, clientY: 20 });
  assert.deepEqual(page.told(), [["buttons", 10, 20, 0]]);
  page.advance(4);
  page.raw(0, 0, { clientX: 30, clientY: 40 });
  page.advance(11);
  assert.equal(page.told().length, 1, "15 ms after first move: still coalescing at 16 ms with local cursor");
  page.advance(1);
  assert.deepEqual(page.told().slice(1), [["buttons", 30, 40, 0]]);

  // Entering relative mode still sends motion every 8 ms even when local cursor is active.
  page.advance(16);
  page.down(2, SECONDARY);
  page.lock.grant();
  page.raw(0, 0, { buttons: SECONDARY });
  page.advance(101);
  page.raw(3, 0, { buttons: SECONDARY });
  page.advance(4);
  page.raw(4, 0, { buttons: SECONDARY });
  page.advance(3);
  assert.equal(page.told().filter(([kind]) => kind === "motion").length, 1, "7 ms after first motion");
  page.advance(1);
  assert.deepEqual(page.told().filter(([kind]) => kind === "motion"), [["motion", 3, 0, SECONDARY], ["motion", 4, 0, SECONDARY]]);
});

test("pointer lock requests OS-scaled lock without unadjustedMovement, discards the first post-lock move and Chromium warp spikes within 100 ms, and never mixes unlocked/locked makeUp", async () => {
  const unhandled = [];
  const hear = (reason) => unhandled.push(reason);
  process.on("unhandledRejection", hear);
  try {
    // Plain requestPointerLock() (no unadjustedMovement) and refused lock falls back cleanly without unhandled rejections.
    const refused = rig({ relativeMode: true });
    refused.lockAnswers.push(() => Promise.reject({ name: "SecurityError" }));
    refused.down(2, SECONDARY);
    await flush();
    assert.deepEqual(refused.locks, [undefined], "never requests unadjustedMovement: true");
    refused.move(5, -3, { buttons: SECONDARY });
    assert.deepEqual(refused.told().slice(1), [["motion", 5, -3, SECONDARY]], "refused lock still tracks movement");

    // Pre-lock move + lock grant: pre-lock makeUp is cleared, first locked move is discarded,
    // and warp spikes (|delta| > 250) within 100 ms are discarded while normal turns pass.
    const page = rig({ relativeMode: true });
    page.down(2, SECONDARY);
    page.move(12, 0, { buttons: SECONDARY, ...coalesced(12) });
    page.lock.grant();
    // First post-lock move is discarded completely (including paired raw/batched).
    page.raw(600, -400, { buttons: SECONDARY });
    page.move(600, -400, { buttons: SECONDARY, ...coalesced(600) });
    page.advance(20);
    // Second warp spike within 100 ms settle window is also discarded.
    page.raw(-500, 300, { buttons: SECONDARY });
    page.move(-500, 300, { buttons: SECONDARY, ...coalesced(-500) });
    page.advance(20);
    assert.deepEqual(page.told().slice(2), [], "neither first locked move nor 100 ms warp spikes leak as motion");
    // Normal camera turn inside settle window passes through cleanly.
    page.raw(15, -10, { buttons: SECONDARY });
    page.advance(8);
    assert.deepEqual(page.told().slice(2), [["motion", 15, -10, SECONDARY]]);
    // After 100 ms settle window, deliberate fast turns > 250 px are permitted.
    page.advance(100);
    page.raw(300, 0, { buttons: SECONDARY });
    page.advance(8);
    assert.deepEqual(page.told().slice(3), [["motion", 300, 0, SECONDARY]]);
    await flush();
    assert.deepEqual(unhandled, [], "no refusal is left unhandled");
  } finally {
    process.off("unhandledRejection", hear);
  }
});

test("a locked drag's movement is summed exactly, fractions kept, at most one message every 8 ms", () => {
  const page = rightDrag();
  page.move(3, -2, { buttons: SECONDARY });
  assert.deepEqual(page.told().slice(1), [["motion", 3, -2, SECONDARY]], "the first goes at once");
  page.advance(2);
  page.move(4, 1, { buttons: SECONDARY });
  page.advance(3);
  page.move(0.5, 0.5, { buttons: SECONDARY });
  page.advance(2);
  assert.equal(page.told().length, 2, "7 ms after the first, nothing more goes");
  page.advance(1);
  assert.deepEqual(page.told().slice(2), [["motion", 4, 1, SECONDARY]], "the sum of what came since, whole counts only");
  page.advance(1);
  page.move(0.5, 0.5, { buttons: SECONDARY });
  page.advance(7);
  assert.deepEqual(page.told().slice(3), [["motion", 1, 1, SECONDARY]], "the halves added up to a whole count");
  page.advance(100);
  for (let step = 0; step < 10; step += 1) page.move(0.1, 0, { buttons: SECONDARY });
  page.advance(8);
  assert.deepEqual(page.told().slice(4), [["motion", 1, 0, SECONDARY]], "ten tenths are one count, not none");
  page.advance(100);
  assert.equal(page.told().length, 5);
  assert.equal(page.timers.length, 0, "a fraction left over keeps no timer running");
});

test("a sum past the bound is split into messages within it, one per tick, adding up exactly", () => {
  const page = rightDrag();
  page.move(20_000, -20_000, { buttons: SECONDARY });
  assert.deepEqual(page.told().slice(1), [["motion", MAX_MOTION, -MAX_MOTION, SECONDARY]]);
  page.advance(7);
  assert.equal(page.told().length, 2);
  page.advance(1);
  assert.deepEqual(page.told().slice(2), [["motion", 3_616, -3_616, SECONDARY]]);
  page.advance(100);
  assert.equal(page.told().length, 3);
});

test("a small in-flight buffer does not stall drag motion, while a backlog past 2048 B holds without dropping until drained", () => {
  const page = rightDrag();
  page.socket.bufferedAmount = 600;
  page.move(2, 0, { buttons: SECONDARY });
  assert.deepEqual(page.told().slice(1), [["motion", 2, 0, SECONDARY]], "in-flight ACK bursts up to 2048 B do not stall drag motion");
  page.advance(8);
  page.socket.bufferedAmount = 2200;
  page.move(3, 1, { buttons: SECONDARY });
  page.advance(8);
  page.move(4, 2, { buttons: SECONDARY });
  page.advance(100);
  assert.equal(page.told().length, 2, "only the press and pre-backlog move");
  page.socket.bufferedAmount = 0;
  page.advance(8);
  assert.deepEqual(page.told().slice(2), [["motion", 7, 3, SECONDARY]]);
});

test("the sum goes before a button changes, under the old set, and the change is a movement of its own; the last release ends the lock", () => {
  const page = rightDrag();
  page.move(5, 0, { buttons: SECONDARY });
  page.advance(1);
  page.move(7, 0, { buttons: SECONDARY });
  page.down(0, SECONDARY | PRIMARY);
  assert.deepEqual(page.told().slice(1), [["motion", 5, 0, SECONDARY], ["motion", 7, 0, SECONDARY], ["motion", 0, 0, SECONDARY | PRIMARY]], "a left press in the right-drag");
  page.up(2, PRIMARY);
  assert.deepEqual(page.told().slice(4), [["motion", 0, 0, PRIMARY]], "the right release; the left is still down, so the lock stays");
  assert.equal(page.document.exits, 0);
  page.advance(8);
  page.move(4, 0, { buttons: PRIMARY });
  page.advance(8);
  page.move(2, 0, { buttons: PRIMARY });
  page.up(0, 0);
  assert.deepEqual(page.told().slice(5), [["motion", 4, 0, PRIMARY], ["motion", 2, 0, PRIMARY], ["motion", 0, 0, 0]]);
  assert.equal(page.document.exits, 1, "every button up gives the cursor back");
  page.lock.settle();
  assert.deepEqual(page.told().slice(8), [], "the lock the page gave up is not an Esc");
  page.move(1, 1);
  page.advance(16);
  assert.deepEqual(page.told().slice(8), [["buttons", 10, 20, 0]], "back to positions");
});

test("a lock granted after the buttons came up is given back at once, and the page's own exit asks for no pause", () => {
  const page = rig({ relativeMode: true });
  page.down(2, SECONDARY);
  page.up(2, 0);
  assert.equal(page.document.exits, 0, "no lock to give back yet");
  page.lock.grant();
  assert.equal(page.document.exits, 1);
  page.lock.settle();
  page.down(2, SECONDARY);
  assert.equal(page.locks.length, 2, "a press right after the page's own exit locks again");
});

test("an Esc mid-drag sends the sum and lets every button go, the right button still down is ignored until it comes up, and a lock is asked for again only after 1250 ms", () => {
  const page = rightDrag();
  page.move(5, 0, { buttons: SECONDARY });
  page.advance(1);
  page.move(3, 0, { buttons: SECONDARY });
  const escAt = page.now();
  page.lock.esc();
  assert.deepEqual(page.told().slice(1), [["motion", 5, 0, SECONDARY], ["motion", 3, 0, SECONDARY], ["motion", 0, 0, 0]]);
  page.down(0, PRIMARY | SECONDARY);
  page.up(0, SECONDARY);
  page.up(2, 0);
  assert.deepEqual(page.told().slice(4), [["buttons", 10, 20, PRIMARY], ["buttons", 10, 20, 0]], "a left press while the right is still down is the left alone, and the right's release sends nothing");
  assert.equal(page.locks.length, 1);
  page.advance(escAt + LOCK_PAUSE_MS - 1 - page.now());
  page.down(2, SECONDARY);
  assert.equal(page.locks.length, 1, "inside the pause no lock is asked for");
  page.move(6, 0, { buttons: SECONDARY });
  assert.deepEqual(page.told().slice(6), [["buttons", 10, 20, SECONDARY], ["motion", 6, 0, SECONDARY]], "the drag goes on as movement");
  page.up(2, 0);
  page.advance(1);
  page.down(2, SECONDARY);
  assert.equal(page.locks.length, 2, "1250 ms after the Esc it asks again");
});

test("a fresh press of a button the page let go of ends its mask, though the release that ended the old press never reached the page", () => {
  const afterEsc = (wait) => {
    const page = rightDrag();
    page.move(5, 0, { buttons: SECONDARY });
    page.lock.esc();
    page.advance(wait);
    page.down(2, SECONDARY);
    return page;
  };
  const late = afterEsc(LOCK_PAUSE_MS + 50);
  assert.deepEqual(late.told().slice(2), [["motion", 0, 0, 0], ["buttons", 10, 20, SECONDARY]], "the press is told after an Esc whose release was never seen");
  assert.equal(late.locks.length, 2, "and after the pause it asks for the lock");
  const early = afterEsc(100);
  assert.deepEqual(early.told().slice(3), [["buttons", 10, 20, SECONDARY]]);
  early.move(6, 0, { buttons: SECONDARY });
  early.advance(8);
  assert.deepEqual(early.told().slice(4), [["motion", 6, 0, SECONDARY]], "inside the pause the drag goes as movement");
  assert.equal(early.locks.length, 1);
  const blurred = rig();
  blurred.down(0, PRIMARY);
  blurred.window.dispatch("blur");
  blurred.down(0, PRIMARY);
  assert.deepEqual(blurred.told(), [["buttons", 10, 20, PRIMARY], ["buttons", 10, 20, 0], ["buttons", 10, 20, PRIMARY]], "a left press after a blur whose release was never seen");
  const chord = rightDrag();
  chord.lock.esc();
  chord.move(0, 0, { buttons: PRIMARY | SECONDARY, button: 0 });
  assert.deepEqual(chord.told().slice(-1), [["buttons", 10, 20, PRIMARY]], "a chorded left press unmasks the left alone");
});

test("a blur or a hidden page lets go of every button held, in either mode, and gives the lock back", () => {
  for (const leave of ["blur", "hidden"]) {
    for (const mode of ["relative", "absolute"]) {
      const page = mode === "relative" ? rightDrag() : rig();
      if (mode === "relative") {
        page.move(5, 0, { buttons: SECONDARY });
        page.advance(1);
        page.move(2, 0, { buttons: SECONDARY });
      } else {
        page.down(0, PRIMARY);
        page.move(0, 0, { buttons: PRIMARY });
        page.advance(1);
        page.move(0, 0, { clientX: 30, clientY: 40, buttons: PRIMARY });
      }
      if (leave === "blur") {
        page.window.dispatch("blur");
      } else {
        page.document.visibilityState = "hidden";
        page.document.dispatch("visibilitychange");
        page.document.visibilityState = "visible";
      }
      const name = `${leave}, ${mode}`;
      if (mode === "relative") {
        assert.deepEqual(page.told().slice(1), [["motion", 5, 0, SECONDARY], ["motion", 2, 0, SECONDARY], ["motion", 0, 0, 0]], name);
        assert.equal(page.document.exits, 1, `${name}: the lock is given back`);
      } else {
        assert.deepEqual(page.told(), [["buttons", 10, 20, PRIMARY], ["buttons", 10, 20, PRIMARY], ["buttons", 10, 20, 0]], `${name}: released where the last position was sent`);
      }
      const pressed = mode === "relative" ? PRIMARY : SECONDARY;
      page.down(pressed === PRIMARY ? 0 : 2, PRIMARY | SECONDARY);
      assert.deepEqual(page.told().at(-1), ["buttons", 10, 20, pressed], `${name}: the button that was down is ignored until it comes up`);
    }
  }
});

test("a host that did not offer the pointer gets no right or middle press, no lock, no movement and no wheel, and the wheel is the browser's", () => {
  const page = rig({ offers: false });
  page.down(2, SECONDARY);
  page.move(9, 9, { buttons: SECONDARY });
  page.up(2, 0);
  page.down(0, PRIMARY);
  const scrolled = page.wheel(120);
  assert.deepEqual(page.told(), [["tag2", 10, 20, false], ["tag2", 10, 20, false], ["tag2", 10, 20, false], ["tag2", 10, 20, true]]);
  assert.deepEqual(page.locks, []);
  assert.equal(scrolled.isPrevented, false);
  page.advance(100);
  assert.equal(page.told().length, 4);
});

test("a plain move never presses a button the page does not hold, and a chorded press starts the drag when relative mode is opted in", () => {
  const page = rig({ relativeMode: true });
  page.move(0, 0, { buttons: PRIMARY });
  assert.deepEqual(page.told(), [["buttons", 10, 20, 0]], "a move that shows a button no press was seen for");
  page.down(0, PRIMARY);
  assert.deepEqual(page.told().slice(1), [["buttons", 10, 20, PRIMARY]]);
  page.move(0, 0, { buttons: PRIMARY | SECONDARY, button: 2, clientX: 30, clientY: 40 });
  assert.deepEqual(page.told().slice(2), [["buttons", 30, 40, PRIMARY | SECONDARY]], "the right press added to the left is absolute at its point");
  assert.deepEqual(page.locks, [undefined]);
  page.move(4, 0, { buttons: PRIMARY | SECONDARY });
  page.advance(8);
  assert.deepEqual(page.told().slice(3), [["motion", 4, 0, PRIMARY | SECONDARY]]);
});

/// Locked moves as Chrome on Windows builds them from raw input (#784): `buttons` shows no press
/// made before the lock, so `buttons` is 0 or only what raw input saw. Sent 10 ms apart, then
/// flushed; what came out is summed. The shape "batched" is the batched move alone; "raw" is a raw
/// move and then the batched move that carries it, as Chrome fires both where it fires
/// pointerrawupdate.
function lockedMoves(page, count, buttons, shape = "batched") {
  const from = page.told().length;
  for (let step = 0; step < count; step += 1) {
    if (shape === "raw") page.raw(7, -2, { buttons });
    page.move(7, -2, { buttons });
    page.advance(10);
  }
  page.advance(16);
  const told = page.told().slice(from);
  return { told, sum: told.reduce(([x, y], [, dx, dy]) => [x + dx, y + dy], [0, 0]) };
}

for (const shape of ["batched", "raw"]) {
  test(`a right-drag whose locked moves all show no buttons stays a drag and keeps the lock (#784), ${shape} moves`, () => {
    const page = rightDrag();
    const { told, sum } = lockedMoves(page, 60, 0, shape);
    assert.ok(told.length > 0 && told.every((message) => message[0] === "motion" && message[3] === SECONDARY), `${shape}: every message holds the right button`);
    assert.deepEqual(sum, [420, -120], `${shape}: the whole movement is told`);
    assert.equal(page.document.exits, 0, `${shape}: the lock is not left`);
    page.up(2, 0);
    assert.deepEqual(page.told().slice(1 + told.length), [["motion", 0, 0, 0]], `${shape}: the release is told`);
    assert.equal(page.document.exits, 1, `${shape}: the lock ends with the release`);
  });

  test(`chords under the lock change only the button they name, whatever the locked moves show (#784), ${shape} moves`, () => {
    const chord = rig({ relativeMode: true });
    chord.down(0, PRIMARY);
    chord.move(0, 0, { buttons: PRIMARY });
    chord.move(0, 0, { buttons: PRIMARY | SECONDARY, button: 2 });
    chord.lock.grant();
    chord.move(0, 0, { buttons: PRIMARY | SECONDARY });
    chord.advance(101);
    const both = lockedMoves(chord, 20, 0, shape);
    assert.deepEqual(both.sum, [140, -40], `${shape}: both held, all movement told`);
    assert.ok(both.told.every((message) => message[3] === (PRIMARY | SECONDARY)), `${shape}: both held`);
    chord.move(0, 0, { buttons: PRIMARY, button: 2 });
    assert.deepEqual(chord.told().at(-1), ["motion", 0, 0, PRIMARY], `${shape}: the right's release; the left is still down`);
    const left = lockedMoves(chord, 20, 0, shape);
    assert.deepEqual(left.sum, [140, -40], `${shape}: the left held, all movement told`);
    assert.ok(left.told.every((message) => message[3] === PRIMARY), `${shape}: the left is held`);
    chord.up(0, 0);
    assert.deepEqual(chord.told().at(-1), ["motion", 0, 0, 0], `${shape}: the last release`);
    assert.equal(chord.document.exits, 1, `${shape}: the lock ends once, with the last button`);

    const seen = rightDrag();
    seen.move(0, 0, { buttons: PRIMARY | SECONDARY, button: 0 });
    assert.deepEqual(seen.told().at(-1), ["motion", 0, 0, PRIMARY | SECONDARY], `${shape}: the left joins the right`);
    const kept = lockedMoves(seen, 5, PRIMARY, shape);
    assert.deepEqual(kept.sum, [35, -10], `${shape}: a move that shows only the left, all movement told`);
    assert.ok(kept.told.every((message) => message[3] === (PRIMARY | SECONDARY)), `${shape}: a move that shows only the left keeps the right`);
    seen.move(0, 0, { buttons: 0, button: 0 });
    assert.deepEqual(seen.told().at(-1), ["motion", 0, 0, SECONDARY], `${shape}: the left's release lets go of the left alone`);
    assert.equal(seen.document.exits, 0, `${shape}: the lock stays`);
    seen.up(2, 0);
    assert.deepEqual(seen.told().at(-1), ["motion", 0, 0, 0], `${shape}: the right's release`);
  });
}

test("outside relative mode, a plain move that shows a lost release lets that button go", () => {
  const page = rig();
  page.down(0, PRIMARY);
  page.advance(16);
  page.move(0, 0, { buttons: 0, clientX: 30, clientY: 40 });
  assert.deepEqual(page.told(), [["buttons", 10, 20, PRIMARY], ["buttons", 30, 40, 0]]);
});

test("a raw move is summed as it arrives, so a locked drag's movement is told at once and paced as before, and the batched move that carries it adds nothing", () => {
  const page = rightDrag();
  page.raw(3, -2, { buttons: SECONDARY });
  assert.deepEqual(page.told().slice(1), [["motion", 3, -2, SECONDARY]], "told before any pointermove");
  page.advance(2);
  page.raw(4, 1, { buttons: SECONDARY });
  page.advance(3);
  page.raw(0.5, 0.5, { buttons: SECONDARY });
  page.move(7.5, -0.5, { buttons: SECONDARY });
  page.advance(3);
  assert.deepEqual(page.told().slice(2), [["motion", 4, 1, SECONDARY]], "8 ms after the first, the sum of the raw moves");
  page.raw(0.5, 0.5, { buttons: SECONDARY });
  page.move(0.5, 0.5, { buttons: SECONDARY });
  page.advance(8);
  assert.deepEqual(page.told().slice(3), [["motion", 1, 1, SECONDARY]]);
  page.advance(100);
  assert.equal(page.told().length, 4, "the batched moves added nothing");
});

test("in absolute mode a raw move's position is told at once and paced at 8 ms (16 ms when bytes queue), without re-reading layout or coalesced moves, and honours pictureSize", () => {
  const page = rig({ pictureSize: () => ({ width: 2000, height: 1000 }) });
  let rectReads = 0;
  let coalescedReads = 0;
  page.canvas.getBoundingClientRect = () => {
    rectReads += 1;
    return { left: 0, top: 0, width: 1000, height: 500 };
  };
  const coalescedSpy = () => {
    coalescedReads += 1;
    return [];
  };
  page.raw(0, 0, { clientX: 30, clientY: 40, getCoalescedEvents: coalescedSpy });
  assert.deepEqual(page.told(), [["buttons", 60, 80, 0]], "maps through pictureSize (2x canvas CSS box)");
  page.advance(4);
  for (let i = 0; i < 20; i += 1) {
    page.raw(0, 0, { clientX: 50, clientY: 60, getCoalescedEvents: coalescedSpy });
  }
  page.move(0, 0, { clientX: 50, clientY: 60 });
  page.advance(3);
  assert.equal(page.told().length, 1, "7 ms after first: still coalescing at 8 ms");
  page.advance(1);
  assert.deepEqual(page.told().slice(1), [["buttons", 100, 120, 0]]);
  assert.equal(rectReads, 1, "getBoundingClientRect is cached across rapid raw moves");
  assert.equal(coalescedReads, 0, "getCoalescedEvents is skipped in absolute mode");
  page.socket.bufferedAmount = 100;
  page.raw(0, 0, { clientX: 70, clientY: 80, getCoalescedEvents: coalescedSpy });
  page.advance(15);
  assert.equal(page.told().length, 2, "steps back to 16 ms while outbound bytes are draining");
  page.advance(1);
  assert.deepEqual(page.told().slice(2), [["buttons", 140, 160, 0]]);
  page.advance(100);
  assert.equal(page.told().length, 3);
  page.pointer.invalidateRect();
  page.raw(0, 0, { clientX: 90, clientY: 100 });
  assert.equal(rectReads, 2, "invalidating refreshes the cached rect on next move");
});

test("the raw moves that came before a button change are told before it, under the old set", () => {
  const page = rightDrag();
  page.raw(5, 0, { buttons: SECONDARY });
  page.advance(1);
  page.raw(7, 0, { buttons: SECONDARY });
  page.move(12, 0, { buttons: SECONDARY });
  page.down(0, SECONDARY | PRIMARY);
  assert.deepEqual(page.told().slice(1), [["motion", 5, 0, SECONDARY], ["motion", 7, 0, SECONDARY], ["motion", 0, 0, SECONDARY | PRIMARY]]);
  page.raw(4, 0, { buttons: SECONDARY | PRIMARY });
  page.raw(2, 0, { buttons: SECONDARY | PRIMARY });
  page.move(6, 0, { buttons: SECONDARY | PRIMARY });
  page.up(0, SECONDARY);
  assert.deepEqual(page.told().slice(4), [["motion", 6, 0, SECONDARY | PRIMARY], ["motion", 0, 0, SECONDARY]]);
});

test("outside relative mode, a raw move that shows a held button is no longer down adds nothing, and the batched move after it lets the button go", () => {
  const absolute = rig();
  absolute.down(0, PRIMARY);
  absolute.advance(16);
  absolute.raw(0, 0, { buttons: 0, clientX: 30, clientY: 40 });
  absolute.move(0, 0, { buttons: 0, clientX: 30, clientY: 40 });
  assert.deepEqual(absolute.told(), [["buttons", 10, 20, PRIMARY], ["buttons", 30, 40, 0]]);
});

test("in relative mode a batched move is summed only until the browser has fired a raw move, and a raw move of a non-primary pointer neither sums nor counts as fired", () => {
  const page = rightDrag();
  page.raw(1, 0, { buttons: SECONDARY, isPrimary: false });
  page.move(4, 0, { buttons: SECONDARY });
  page.advance(8);
  page.raw(2, 0, { buttons: SECONDARY });
  page.move(2, 0, { buttons: SECONDARY });
  page.advance(8);
  page.move(5, 0, { buttons: SECONDARY });
  page.advance(8);
  assert.deepEqual(page.told().slice(1), [["motion", 4, 0, SECONDARY], ["motion", 2, 0, SECONDARY]], "a batched move adds nothing after a raw one, whether a raw move came since the last or not");
  page.advance(100);
  assert.equal(page.told().length, 3);
});

test("in absolute mode a batched move is taken unless a raw move came since the one before it, decided per move, and a raw move of a non-primary pointer does not cover", () => {
  const page = rig();
  page.raw(0, 0, { clientX: 30, clientY: 40 });
  page.move(0, 0, { clientX: 30, clientY: 40 });
  page.advance(16);
  page.move(0, 0, { clientX: 50, clientY: 60 });
  page.advance(16);
  page.raw(0, 0, { clientX: 1, clientY: 1, isPrimary: false });
  page.move(0, 0, { clientX: 70, clientY: 80 });
  page.advance(16);
  assert.deepEqual(page.told(), [["buttons", 30, 40, 0], ["buttons", 50, 60, 0], ["buttons", 70, 80, 0]]);
  page.advance(100);
  assert.equal(page.told().length, 3);
});

/// The list a browser gives of the moves an event covers, one movement each.
function coalesced(...movements) {
  return { getCoalescedEvents: () => movements.map((movementX) => ({ movementX, movementY: 0 })) };
}

/// The horizontal movement the host was told in all, from message `from` on.
function motionSince(page, from = 0) {
  page.advance(100);
  return page.told().slice(from).reduce((sum, message) => (message[0] === "motion" ? sum + message[1] : sum), 0);
}

test("the first raw move after a press or a release can come short, and the batched move that follows makes up what it lacked, every time", () => {
  const page = unlockedRightDrag();
  page.raw(0, 0, { buttons: SECONDARY });
  page.move(2, 0, { buttons: SECONDARY, ...coalesced(2) });
  page.advance(8);
  assert.deepEqual(page.told().slice(1), [["motion", 2, 0, SECONDARY]], "the move the raw one reported as nothing");
  page.raw(2, 0, { buttons: SECONDARY });
  page.move(2, 0, { buttons: SECONDARY, ...coalesced(2) });
  page.advance(8);
  assert.deepEqual(page.told().slice(2), [["motion", 2, 0, SECONDARY]], "a move after the first is summed from its raw move alone");
  page.up(2, 0);
  page.advance(16);
  page.down(2, SECONDARY);
  page.raw(0, 0, { buttons: SECONDARY });
  page.move(2, 0, { buttons: SECONDARY, ...coalesced(2) });
  page.advance(8);
  assert.deepEqual(page.told().slice(4), [["buttons", 10, 20, SECONDARY], ["motion", 2, 0, SECONDARY]], "the next press is made up again");
});

test("two raw moves before the first batched move are told once each, and the batched move adds only what the first of them lacked", () => {
  const page = unlockedRightDrag();
  page.raw(0, 0, { buttons: SECONDARY });
  page.raw(2, 0, { buttons: SECONDARY });
  page.move(4, 0, { buttons: SECONDARY, ...coalesced(2, 2) });
  page.advance(8);
  assert.deepEqual(page.told().slice(1), [["motion", 2, 0, SECONDARY], ["motion", 2, 0, SECONDARY]]);
  page.advance(100);
  assert.equal(page.told().length, 3);
});

test("a first batched move that comes before the raw move of its last move is not told twice", () => {
  const page = unlockedRightDrag();
  page.raw(0, 0, { buttons: SECONDARY });
  page.move(4, 0, { buttons: SECONDARY, ...coalesced(2, 2) });
  page.raw(2, 0, { buttons: SECONDARY });
  page.advance(8);
  assert.deepEqual(page.told().slice(1), [["motion", 2, 0, SECONDARY], ["motion", 2, 0, SECONDARY]], "4 in all, not 6");
  page.advance(100);
  assert.equal(page.told().length, 3);
});

test("a browser that gives no coalesced list is made up from the batched move's own movement less the raw moves summed", () => {
  const page = unlockedRightDrag();
  page.raw(0, 0, { buttons: SECONDARY });
  page.raw(3, 0, { buttons: SECONDARY });
  page.move(5, 0, { buttons: SECONDARY });
  page.advance(8);
  assert.deepEqual(page.told().slice(1), [["motion", 3, 0, SECONDARY], ["motion", 2, 0, SECONDARY]]);
});

test("after the first batched move, one that comes before the raw move of its last move adds nothing", () => {
  const page = unlockedRightDrag();
  page.raw(2, 0, { buttons: SECONDARY });
  page.move(2, 0, { buttons: SECONDARY, ...coalesced(2) });
  page.raw(2, 0, { buttons: SECONDARY });
  page.move(4, 0, { buttons: SECONDARY, ...coalesced(2, 2) });
  page.raw(2, 0, { buttons: SECONDARY });
  page.advance(8);
  assert.deepEqual(page.told().slice(1), [["motion", 2, 0, SECONDARY], ["motion", 4, 0, SECONDARY]], "6 in all");
  page.advance(100);
  assert.equal(page.told().length, 3);
});

// A right-drag that has come and gone, ended on a raw move or on a batched one, and a new press:
// the page has seen raw moves by then, as a real page always has.
function secondDrag(isRawLast) {
  const page = unlockedRightDrag();
  page.raw(2, 0, { buttons: SECONDARY });
  page.move(2, 0, { buttons: SECONDARY, ...coalesced(2) });
  if (isRawLast) page.raw(2, 0, { buttons: SECONDARY });
  page.up(2, 0);
  page.advance(16);
  page.down(2, SECONDARY);
  return page;
}

test("a raw move the browser coalesced is told by the sum of its entries, and the first one after a press, which reports nothing of its own, is made up by the batched move", () => {
  const page = unlockedRightDrag();
  page.raw(0, 0, { buttons: SECONDARY, ...coalesced(0, 2, 2, 2, 2, 2, 2) });
  page.move(14, 0, { buttons: SECONDARY, ...coalesced(2, 2, 2, 2, 2, 2, 2) });
  assert.equal(motionSince(page, 1), 14, "seven moves of 2, none lost");
});

test("a first batched move that comes before every raw move it covers is told once, whether or not the last raw move of the drag before came after its last batched move", () => {
  const rawMoves = {
    "one by one": (page) => {
      page.raw(0, 0, { buttons: SECONDARY });
      for (let step = 0; step < 6; step += 1) page.raw(2, 0, { buttons: SECONDARY });
    },
    coalesced: (page) => {
      page.raw(0, 0, { buttons: SECONDARY });
      page.raw(12, 0, { buttons: SECONDARY, ...coalesced(2, 2, 2, 2, 2, 2) });
    },
  };
  for (const isRawLast of [true, false]) {
    for (const [shape, covered] of Object.entries(rawMoves)) {
      const page = secondDrag(isRawLast);
      const from = page.told().length;
      page.move(14, 0, { buttons: SECONDARY, ...coalesced(2, 2, 2, 2, 2, 2, 2) });
      covered(page);
      assert.equal(motionSince(page, from), 14, `raw moves ${shape}, ${isRawLast ? "a raw move" : "a batched move"} last before`);
    }
  }
});

test("after the first move, a batched move that comes before the raw moves it covers adds nothing", () => {
  const page = unlockedRightDrag();
  page.raw(2, 0, { buttons: SECONDARY });
  page.move(2, 0, { buttons: SECONDARY, ...coalesced(2) });
  page.move(14, 0, { buttons: SECONDARY, ...coalesced(2, 2, 2, 2, 2, 2, 2) });
  page.raw(14, 0, { buttons: SECONDARY, ...coalesced(2, 2, 2, 2, 2, 2, 2) });
  assert.equal(motionSince(page, 1), 16, "the first move and the seven after it");
});

test("when two batched moves come before any raw move, the first raw move is made up against the first of them", () => {
  const page = secondDrag(true);
  const from = page.told().length;
  page.move(5, 0, { buttons: SECONDARY, ...coalesced(3, 2) });
  page.move(4, 0, { buttons: SECONDARY, ...coalesced(4) });
  page.raw(0, 0, { buttons: SECONDARY });
  page.raw(2, 0, { buttons: SECONDARY });
  page.raw(4, 0, { buttons: SECONDARY });
  assert.equal(motionSince(page, from), 9, "3, 2 and 4, the short first raw move lacking 3");
});

test("after a chorded press the first move is made up whichever of its raw and batched moves comes first", () => {
  const orders = {
    "batched move first": (page) => {
      page.move(14, 0, { buttons: SECONDARY | PRIMARY, ...coalesced(2, 2, 2, 2, 2, 2, 2) });
      page.raw(0, 0, { buttons: SECONDARY | PRIMARY });
      page.raw(12, 0, { buttons: SECONDARY | PRIMARY, ...coalesced(2, 2, 2, 2, 2, 2) });
    },
    "coalesced raw move first": (page) => {
      page.raw(0, 0, { buttons: SECONDARY | PRIMARY, ...coalesced(0, 2, 2, 2, 2, 2, 2) });
      page.move(14, 0, { buttons: SECONDARY | PRIMARY, ...coalesced(2, 2, 2, 2, 2, 2, 2) });
    },
  };
  for (const [name, order] of Object.entries(orders)) {
    const page = rightDrag();
    page.raw(1, 0, { buttons: SECONDARY });
    page.advance(8);
    page.move(0, 0, { buttons: SECONDARY | PRIMARY, button: 0 });
    const from = page.told().length;
    order(page);
    assert.equal(motionSince(page, from), 14, name);
  }
});

test("the wheel is summed in pixels, paced as the pointer is, and sent after the position that came before it", () => {
  const page = rig();
  const first = page.wheel(120);
  assert.equal(first.isPrevented, true);
  assert.deepEqual(page.told(), [["wheel", 0, 120]], "the first goes at once");
  page.advance(1);
  page.wheel(3, { deltaMode: 1 });
  page.advance(1);
  page.wheel(1, { deltaMode: 2 });
  page.advance(5);
  assert.equal(page.told().length, 1, "paced at 8 ms like an unblocked position");
  page.advance(1);
  assert.deepEqual(page.told().slice(1), [["wheel", 0, 120 + 500]], "three lines are 120 pixels and a page is the host's height");
  page.advance(100);
  page.wheel(-10_000);
  page.advance(8);
  page.advance(8);
  assert.deepEqual(page.told().slice(2), [["wheel", 0, -MAX_WHEEL], ["wheel", 0, -MAX_WHEEL], ["wheel", 0, -(10_000 - 2 * MAX_WHEEL)]], "split within the bound, the sign the page's own");
  page.advance(100);
  page.wheel(0.5, { deltaX: 0.5 });
  page.wheel(0.5, { deltaX: 0.5 });
  page.advance(8);
  assert.deepEqual(page.told().slice(5), [["wheel", 1, 1]], "halves add up");
  const zoom = page.wheel(100, { ctrlKey: true });
  assert.equal(zoom.isPrevented, true, "Ctrl+wheel zoom passes through to the host instead of zooming the browser page");
  page.advance(100);
  assert.deepEqual(page.told().slice(6), [["wheel", 0, 100]]);
  page.move(0, 0, { clientX: 1, clientY: 1 });
  page.advance(1);
  page.move(0, 0, { clientX: 2, clientY: 2 });
  page.wheel(7);
  page.advance(8);
  assert.deepEqual(page.told().slice(7), [["buttons", 1, 1, 0], ["buttons", 2, 2, 0], ["wheel", 0, 7]], "the wheel follows the position in the same flush");
  page.wheel(9);
  page.down(0, PRIMARY);
  assert.deepEqual(page.told().slice(10), [["wheel", 0, 9], ["buttons", 10, 20, PRIMARY]], "a press never passes the wheel that came before it");
});

test("a reset sends nothing and clears the sum, the wheel and the timers, so the next session gets none of them", () => {
  const page = rightDrag();
  page.move(5, 0, { buttons: SECONDARY });
  page.advance(1);
  page.move(7, 0, { buttons: SECONDARY });
  page.wheel(30);
  page.pointer.reset();
  page.lock.settle();
  assert.equal(page.document.exits, 1, "the lock is given back");
  assert.equal(page.timers.length, 0, "no timer is left to fire for a session that is over");
  page.advance(100);
  assert.deepEqual(page.told().slice(1), [["motion", 5, 0, SECONDARY]], "only what was sent before the reset");
  page.move(0, 0, { buttons: SECONDARY });
  assert.deepEqual(page.told().slice(2), [["buttons", 10, 20, 0]], "the button still down cannot come back as a press");
  page.up(2, 0);
  page.down(2, SECONDARY);
  page.lock.grant();
  page.move(0, 0, { buttons: SECONDARY });
  page.advance(101);
  page.move(1, 0, { buttons: SECONDARY });
  page.advance(8);
  assert.deepEqual(page.told().slice(3), [["buttons", 10, 20, SECONDARY], ["motion", 1, 0, SECONDARY]], "a new drag starts from nothing");
});

test("letting go for a change of route sends what is pending before the release, in either mode, and ignores the button still down", () => {
  for (const mode of ["relative", "absolute"]) {
    const page = mode === "relative" ? rightDrag() : rig();
    if (mode === "relative") {
      page.move(5, 0, { buttons: SECONDARY });
      page.advance(1);
      page.move(2, 0, { buttons: SECONDARY });
      page.wheel(30);
    } else {
      page.down(0, PRIMARY);
      page.move(0, 0, { clientX: 30, clientY: 40, buttons: PRIMARY });
      page.advance(1);
      page.move(0, 0, { clientX: 50, clientY: 60, buttons: PRIMARY });
    }
    page.pointer.letGo();
    if (mode === "relative") {
      assert.deepEqual(page.told().slice(1), [["motion", 5, 0, SECONDARY], ["motion", 2, 0, SECONDARY], ["wheel", 0, 30], ["motion", 0, 0, 0]], mode);
      assert.equal(page.document.exits, 1, "the lock is given back");
    } else {
      assert.deepEqual(page.told(), [["buttons", 10, 20, PRIMARY], ["buttons", 30, 40, PRIMARY], ["buttons", 50, 60, 0]], "released at the newest position, the one still queued");
    }
    const told = page.told().length;
    page.advance(100);
    page.move(0, 0, { buttons: mode === "relative" ? SECONDARY : PRIMARY });
    page.advance(100);
    assert.ok(page.told().length > told && page.told().slice(told).every((entry) => entry.at(-1) === 0), `${mode}: the button still down is not pressed again`);
  }
});

test("letting go with nothing held sends nothing and drops nothing: movement and wheel pending go out on their own pacing", () => {
  const page = rig();
  page.move(0, 0, { clientX: 1, clientY: 1 });
  page.advance(1);
  page.move(0, 0, { clientX: 2, clientY: 2 });
  page.wheel(7);
  page.pointer.letGo();
  assert.deepEqual(page.told(), [["buttons", 1, 1, 0]], "nothing goes at once");
  page.advance(16);
  assert.deepEqual(page.told().slice(1), [["buttons", 2, 2, 0], ["wheel", 0, 7]], "what waited goes as it would have");
});

function fakePng(extraBytes = 32) {
  const bytes = new Uint8Array(8 + extraBytes);
  bytes.set([137, 80, 78, 71, 13, 10, 26, 10]);
  return bytes;
}

test("createCursor applies strict keywords, validated 2x PNG blobs with clamped hotspots, 32-shape LRU eviction, and deterministic revocation on canvas only", () => {
  const created = [];
  const revoked = [];
  let seq = 0;
  const canvas = { style: { cursor: "" } };
  const cursor = createCursor({
    canvas,
    createObjectURL: () => {
      const url = `blob:https://example.test/${++seq}`;
      created.push(url);
      return url;
    },
    revokeObjectURL: (url) => revoked.push(url),
    supportsImageSet: () => true,
    maxShapes: 3,
  });

  // Strict CSS keyword allowlist: valid code & name work, unknown or hostile strings fall back to default.
  cursor.keyword(1);
  assert.equal(canvas.style.cursor, "text");
  cursor.keyword("ew-resize");
  assert.equal(canvas.style.cursor, "ew-resize");
  cursor.keyword(99);
  assert.equal(canvas.style.cursor, "default");
  cursor.keyword('url("https://evil.example/x.png"), auto');
  assert.equal(canvas.style.cursor, "default", "never passes untrusted strings into CSS");
  cursor.hidden();
  assert.equal(canvas.style.cursor, "none");

  // Rejects bad PNG signature, oversized dimensions, or >128 CSS px.
  assert.equal(cursor.shape({ id: 1, width: 32, height: 32, hotspotX: 0, hotspotY: 0, scale: 1, png: new Uint8Array(40) }), false);
  assert.equal(cursor.shape({ id: 1, width: 257, height: 32, hotspotX: 0, hotspotY: 0, scale: 2, png: fakePng() }), false);
  assert.equal(cursor.shape({ id: 1, width: 200, height: 32, hotspotX: 0, hotspotY: 0, scale: 1, png: fakePng() }), false, ">128 CSS px refused");
  assert.equal(created.length, 0);

  // Valid 2x PNG shape: scales and clamps hotspot to CSS pixels, uses image-set.
  assert.equal(cursor.shape({ id: 10, width: 64, height: 64, hotspotX: 99, hotspotY: 11, scale: 2, png: fakePng() }), true);
  assert.equal(canvas.style.cursor, 'image-set(url("blob:https://example.test/1") 2x) 31 6, auto');
  assert.equal(cursor.shape({ id: 11, width: 32, height: 32, hotspotX: 4, hotspotY: 5, scale: 1, png: fakePng() }), true);
  assert.equal(canvas.style.cursor, 'url("blob:https://example.test/2") 4 5, auto');
  assert.equal(cursor.shape({ id: 12, width: 32, height: 32, hotspotX: 1, hotspotY: 2, scale: 1, png: fakePng() }), true);

  // Touching id 10 refreshes its LRU position so inserting id 13 evicts id 11 (revoking blob #2).
  assert.equal(cursor.use(10), true);
  assert.equal(canvas.style.cursor, 'image-set(url("blob:https://example.test/1") 2x) 31 6, auto');
  assert.equal(cursor.shape({ id: 13, width: 32, height: 32, hotspotX: 0, hotspotY: 0, scale: 1, png: fakePng() }), true);
  assert.deepEqual(revoked, ["blob:https://example.test/2"], "evicted LRU shape's blob URL is revoked immediately");
  assert.equal(cursor.use(11), false, "evicted shape is no longer cached");
  assert.equal(canvas.style.cursor, "default", "unknown CursorUse id falls back to default");

  // Reset revokes every remaining blob URL and clears canvas cursor.
  cursor.reset();
  assert.equal(cursor.isActive(), false);
  assert.equal(cursor.cacheSize(), 0);
  assert.equal(canvas.style.cursor, "");
  assert.deepEqual(revoked.sort(), [
    "blob:https://example.test/1",
    "blob:https://example.test/2",
    "blob:https://example.test/3",
    "blob:https://example.test/4",
  ]);
});

test("with local OS cursor active, unheld hover coalesces at 16 ms (512 B cap) while active drags run at 8 ms (2048 B cap)", () => {
  const page = rig({ localCursor: true });

  // Unheld hover with local cursor coalesces at 16 ms and backs off past 512 B.
  page.raw(0, 0, { clientX: 10, clientY: 10, buttons: 0 });
  assert.deepEqual(page.told(), [["buttons", 10, 10, 0]]);
  page.raw(0, 0, { clientX: 20, clientY: 10, buttons: 0 });
  page.advance(8);
  assert.equal(page.told().length, 1, "unheld hover stays coalesced at 16 ms");
  page.advance(8);
  assert.deepEqual(page.told().at(-1), ["buttons", 20, 10, 0]);
  page.socket.bufferedAmount = 600;
  page.raw(0, 0, { clientX: 25, clientY: 10, buttons: 0 });
  page.advance(32);
  assert.equal(page.told().length, 2, "unheld hover pauses past 512 B");
  page.socket.bufferedAmount = 0;

  // Primary drag (held !== 0) runs at 8 ms even with local cursor and bufferedAmount up to 2048 B.
  page.down(0, PRIMARY, { clientX: 30, clientY: 10 });
  page.socket.bufferedAmount = 1024;
  page.raw(0, 0, { clientX: 40, clientY: 10, buttons: PRIMARY });
  assert.deepEqual(page.told().at(-1), ["buttons", 40, 10, PRIMARY], "first drag move goes immediately despite 1024 B buffer");
  page.raw(0, 0, { clientX: 50, clientY: 10, buttons: PRIMARY });
  page.advance(7);
  assert.deepEqual(page.told().at(-1), ["buttons", 40, 10, PRIMARY], "drags pace at 8 ms");
  page.advance(1);
  assert.deepEqual(page.told().at(-1), ["buttons", 50, 10, PRIMARY], "drags send every 8 ms even with local cursor + 1024 B buffer");

  // Past 2048 B even drags back off without dropping until drained.
  page.socket.bufferedAmount = 2200;
  page.raw(0, 0, { clientX: 60, clientY: 10, buttons: PRIMARY });
  page.advance(24);
  assert.deepEqual(page.told().at(-1), ["buttons", 50, 10, PRIMARY]);
  page.socket.bufferedAmount = 0;
  page.advance(8);
  assert.deepEqual(page.told().at(-1), ["buttons", 60, 10, PRIMARY]);
});

test("keys flush coalesced wheel, relative motion, and absolute pointer moves before sending any key transition", () => {
  const page = rig({ relativeMode: true });
  page.session.offersKeys = true;
  page.session.tab.key = (code, down, repeat) => {
    page.told(); // assert prior seal/send parity
    return ["key", code, down, repeat];
  };
  // Track the exact wire order across both pointer and key messages on the shared socket.
  const wire = [];
  const origSend = page.socket.send;
  page.socket.send = (bytes) => {
    if (Array.isArray(bytes) && bytes[0] === "key") {
      wire.push(bytes);
      return;
    }
    const idx = bytes[0] - 1;
    origSend(bytes);
    wire.push(page.told()[idx]);
  };
  page.canvas.tabIndex = -1;
  page.canvas.focus = () => { page.document.activeElement = page.canvas; };
  page.document.activeElement = page.canvas;
  page.document.fullscreenElement = null;
  createKeys({
    canvas: page.canvas,
    current: () => page.session,
    isOver: () => false,
    isShowing: () => true,
    beforeKey: () => page.pointer.flushPending(),
  });

  // 1. Ctrl+scroll: buffered wheel delta must flush BEFORE ControlLeft keyup.
  page.canvas.dispatch("keydown", { code: "ControlLeft", repeat: false, stopPropagation() {} });
  page.wheel(120); // sent immediately
  page.advance(2);
  page.wheel(80); // buffered waiting for pump timer
  page.canvas.dispatch("keyup", { code: "ControlLeft", repeat: false, stopPropagation() {} });
  assert.deepEqual(wire, [
    ["key", "ControlLeft", true, false],
    ["wheel", 0, 120],
    ["wheel", 0, 80],
    ["key", "ControlLeft", false, false],
  ], "buffered wheel delta flushes strictly before Ctrl release");

  // 2. Shift+relative drag: buffered motion must flush BEFORE ShiftLeft keyup.
  wire.length = 0;
  page.down(2, SECONDARY);
  page.lock.grant();
  page.move(0, 0, { buttons: SECONDARY });
  page.advance(101);
  page.canvas.dispatch("keydown", { code: "ShiftLeft", repeat: false, stopPropagation() {} });
  page.move(10, 0, { buttons: SECONDARY }); // sent immediately
  page.advance(2);
  page.move(15, -5, { buttons: SECONDARY }); // buffered waiting for pump timer
  page.canvas.dispatch("keyup", { code: "ShiftLeft", repeat: false, stopPropagation() {} });
  assert.deepEqual(wire.slice(1), [
    ["key", "ShiftLeft", true, false],
    ["motion", 10, 0, SECONDARY],
    ["motion", 15, -5, SECONDARY],
    ["key", "ShiftLeft", false, false],
  ], "buffered relative motion flushes strictly before Shift release");
  page.up(2, 0);

  // 3. Absolute hover move before hotkey: queued absolute move flushes BEFORE KeyA keydown.
  wire.length = 0;
  page.advance(20);
  page.move(0, 0, { clientX: 100, clientY: 50, buttons: 0 }); // sent immediately
  page.advance(2);
  page.move(0, 0, { clientX: 250, clientY: 120, buttons: 0 }); // buffered in queuedMove
  page.canvas.dispatch("keydown", { code: "KeyA", repeat: false, stopPropagation() {} });
  assert.deepEqual(wire, [
    ["buttons", 100, 50, 0],
    ["buttons", 250, 120, 0],
    ["key", "KeyA", true, false],
  ], "queued absolute move flushes strictly before hotkey");
});

test("datagram reliable Motion/Wheel stays at 8 ms on clean links, widens adaptively under slot pressure, flushes on direction change, and returns to 8 ms when clear", () => {
  const page = rig({ relativeMode: true, localCursor: true });
  let pressure = { reliableInFlight: 2, reliableWaiting: 0, srttUs: 20_000, outstandingCap: 16 };
  const dgEvents = [];
  page.session.tab.datagramInputPressure = () => pressure;
  page.session.tab.datagramPointerButtons = () => {};
  page.session.tab.datagramMotion = () => {};
  page.session.tab.datagramWheel = () => {};
  page.session.lane = {
    canSendInput: () => true,
    sendPointerButtons: (x, y, b) => { dgEvents.push(["buttons", x, y, b]); return true; },
    sendMotion: (dx, dy, b) => { dgEvents.push(["motion", dx, dy, b]); return true; },
    sendWheel: (dx, dy) => { dgEvents.push(["wheel", dx, dy]); return true; },
  };

  // 1. Clean low-RTT link keeps crisp 8 ms wheel cadence even with local cursor active.
  page.wheel(10);
  assert.deepEqual(dgEvents, [["wheel", 0, 10]]);
  page.advance(2);
  page.wheel(20);
  page.advance(5);
  assert.equal(dgEvents.length, 1, "still waiting at 7 ms");
  page.advance(1);
  assert.deepEqual(dgEvents.at(-1), ["wheel", 0, 20], "fires at crisp 8 ms on clean link");

  // 2. High-RTT slot pressure (inFlight=10/16, srtt=240ms -> 240/(16*0.75) = 20 ms) widens cadence and sums deltas.
  pressure = { reliableInFlight: 10, reliableWaiting: 0, srttUs: 240_000, outstandingCap: 16 };
  page.advance(2);
  page.wheel(30);
  page.advance(8);
  page.wheel(40);
  page.advance(9); // total 19 ms since last send
  assert.equal(dgEvents.length, 2, "remains coalesced before 20 ms under high-RTT slot pressure");
  page.advance(1); // total 20 ms
  assert.deepEqual(dgEvents.at(-1), ["wheel", 0, 70], "sums compatible deltas and emits at 20 ms paced interval");

  // 3. Reversing scroll direction while coalesced flushes prior positive delta immediately instead of cancelling.
  page.advance(3);
  page.wheel(50);
  page.advance(3);
  page.wheel(-25);
  assert.deepEqual(dgEvents.at(-1), ["wheel", 0, 50], "reversing direction flushes pending +50 immediately");
  page.advance(20);
  assert.deepEqual(dgEvents.at(-1), ["wheel", 0, -25], "reversed -25 follows intact");

  // 4. Waiting overflow (reliableWaiting > 0) widens even at modest RTT and clamps at 50 ms.
  pressure = { reliableInFlight: 16, reliableWaiting: 20, srttUs: 800_000, outstandingCap: 16 };
  page.advance(5);
  page.wheel(15);
  page.advance(44); // total 49 ms since last send
  assert.equal(dgEvents.length, 5, "clamped at 50 ms max under heavy waiting/RTT pressure");
  page.advance(1);
  assert.deepEqual(dgEvents.at(-1), ["wheel", 0, 15]);

  // 5. Once pressure clears, cadence returns immediately to 8 ms (also verified in relative Motion mode).
  pressure = { reliableInFlight: 2, reliableWaiting: 0, srttUs: 240_000, outstandingCap: 16 };
  page.advance(2);
  page.wheel(12);
  page.advance(6); // total 8 ms since last send
  assert.deepEqual(dgEvents.at(-1), ["wheel", 0, 12], "immediately returns to crisp 8 ms when pressure clears");

  // 6. Relative motion reverses flush immediately and widens under pressure without losing sums.
  dgEvents.length = 0;
  page.down(2, SECONDARY);
  page.lock.grant();
  page.move(0, 0, { buttons: SECONDARY });
  page.advance(101);
  pressure = { reliableInFlight: 12, reliableWaiting: 0, srttUs: 300_000, outstandingCap: 16 }; // 300 / 12 = 25 ms
  page.move(10, 0, { buttons: SECONDARY }); // sent at once
  page.advance(5);
  page.move(8, 0, { buttons: SECONDARY });
  page.advance(5);
  page.move(7, 0, { buttons: SECONDARY });
  page.advance(14); // 24 ms since last send
  assert.deepEqual(dgEvents.slice(1), [["motion", 10, 0, SECONDARY]]);
  page.advance(1); // 25 ms
  assert.deepEqual(dgEvents.slice(1), [["motion", 10, 0, SECONDARY], ["motion", 15, 0, SECONDARY]]);
  // Direction reversal flushes +6 before queueing -4.
  page.advance(4);
  page.move(6, 0, { buttons: SECONDARY });
  page.advance(2);
  page.move(-4, 0, { buttons: SECONDARY });
  assert.deepEqual(dgEvents.at(-1), ["motion", 6, 0, SECONDARY], "relative motion reversal flushes prior delta immediately");
  page.advance(25);
  assert.deepEqual(dgEvents.at(-1), ["motion", -4, 0, SECONDARY]);
  page.up(2, 0);
});

test("reliableCadenceMs prefers direct numeric datagramInputCadenceMs without calling datagramInputPressure", () => {
  const page = rig({ relativeMode: true, localCursor: true });
  let cadenceMs = 24;
  let cadenceCalls = 0;
  let pressureCalls = 0;
  const dgEvents = [];
  page.session.tab.datagramInputCadenceMs = () => {
    cadenceCalls += 1;
    return cadenceMs;
  };
  page.session.tab.datagramInputPressure = () => {
    pressureCalls += 1;
    throw new Error("should not call datagramInputPressure when datagramInputCadenceMs exists");
  };
  page.session.tab.datagramWheel = () => {};
  page.session.lane = {
    canSendInput: () => true,
    sendWheel: (dx, dy) => { dgEvents.push(["wheel", dx, dy]); return true; },
  };

  page.wheel(10);
  assert.deepEqual(dgEvents, [["wheel", 0, 10]]);
  page.advance(4);
  page.wheel(15);
  page.advance(19);
  assert.equal(dgEvents.length, 1);
  page.advance(1);
  assert.deepEqual(dgEvents.at(-1), ["wheel", 0, 15]);
  assert.ok(cadenceCalls > 0);
  assert.equal(pressureCalls, 0);

  cadenceMs = 8;
  page.advance(2);
  page.wheel(12);
  page.advance(6);
  assert.deepEqual(dgEvents.at(-1), ["wheel", 0, 12]);
  assert.equal(pressureCalls, 0);
});

test("createPointer observes canvas with ResizeObserver to invalidate cachedRect", () => {
  const prevResizeObserver = globalThis.ResizeObserver;
  const observed = [];
  let triggerResize = null;
  globalThis.ResizeObserver = class {
    constructor(cb) {
      triggerResize = cb;
    }
    observe(target) {
      observed.push(target);
    }
  };
  try {
    const page = rig();
    assert.deepEqual(observed, [page.canvas]);
    let rectCalls = 0;
    let rectWidth = 400;
    page.canvas.getBoundingClientRect = () => {
      rectCalls += 1;
      return { left: 0, top: 0, width: rectWidth, height: 300 };
    };
    page.move(0, 0, { clientX: 200, clientY: 150, buttons: 0 });
    assert.equal(rectCalls, 1);
    assert.deepEqual(page.told().at(-1), ["buttons", 500, 250, 0]);
    rectWidth = 200;
    triggerResize();
    page.advance(20);
    page.move(0, 0, { clientX: 100, clientY: 150, buttons: 0 });
    assert.equal(rectCalls, 2);
    assert.deepEqual(page.told().at(-1), ["buttons", 500, 250, 0]);
  } finally {
    globalThis.ResizeObserver = prevResizeObserver;
  }
});

test("two-finger touch scroll releases primary hold, sends wheel deltas, and suppresses stray lift clicks", () => {
  const page = rig();
  page.canvas.dispatch("pointerdown", { isPrimary: true, pointerId: 1, pointerType: "touch", button: 0, buttons: PRIMARY, clientX: 100, clientY: 100 });
  assert.deepEqual(page.told(), [["buttons", 100, 100, PRIMARY]]);

  page.canvas.dispatch("pointerdown", { isPrimary: false, pointerId: 2, pointerType: "touch", button: 0, buttons: PRIMARY, clientX: 120, clientY: 100 });
  assert.deepEqual(page.told().at(-1), ["buttons", 120, 100, 0]);

  page.canvas.dispatch("pointermove", { isPrimary: true, pointerId: 1, pointerType: "touch", button: -1, buttons: PRIMARY, clientX: 100, clientY: 60 });
  page.canvas.dispatch("pointermove", { isPrimary: false, pointerId: 2, pointerType: "touch", button: -1, buttons: PRIMARY, clientX: 120, clientY: 60 });
  page.advance(20);
  const wheels = page.told().filter((entry) => entry[0] === "wheel");
  assert.ok(wheels.length > 0, "two-finger move emits wheel events");
  const totalDy = wheels.reduce((acc, entry) => acc + entry[2], 0);
  assert.equal(totalDy, 40, "two-finger upward swipe scrolls down by centroid delta");

  const countBeforeLift = page.told().length;
  page.canvas.dispatch("pointerup", { isPrimary: false, pointerId: 2, pointerType: "touch", button: 0, buttons: PRIMARY, clientX: 120, clientY: 60 });
  page.canvas.dispatch("pointerup", { isPrimary: true, pointerId: 1, pointerType: "touch", button: 0, buttons: 0, clientX: 100, clientY: 60 });
  assert.equal(page.told().length, countBeforeLift, "lifting two-finger scroll fingers sends no stray button release");

  page.canvas.dispatch("pointerdown", { isPrimary: true, pointerId: 3, pointerType: "touch", button: 0, buttons: PRIMARY, clientX: 50, clientY: 50 });
  page.canvas.dispatch("pointerup", { isPrimary: true, pointerId: 3, pointerType: "touch", button: 0, buttons: 0, clientX: 50, clientY: 50 });
  assert.deepEqual(page.told().slice(-2), [
    ["buttons", 50, 50, PRIMARY],
    ["buttons", 50, 50, 0],
  ]);
});

test("single-finger touch long-press triggers secondary click after 500 ms and moving past slop cancels it", () => {
  const page = rig();
  page.canvas.dispatch("pointerdown", { isPrimary: true, pointerId: 10, pointerType: "touch", button: 0, buttons: PRIMARY, clientX: 80, clientY: 90 });
  assert.deepEqual(page.told(), [["buttons", 80, 90, PRIMARY]]);

  page.advance(499);
  assert.equal(page.told().length, 1, "does not fire right-click before 500 ms");

  page.advance(1);
  assert.deepEqual(page.told().slice(-3), [
    ["buttons", 80, 90, 0],
    ["buttons", 80, 90, SECONDARY],
    ["buttons", 80, 90, 0],
  ]);

  const countBeforeUp = page.told().length;
  page.canvas.dispatch("pointerup", { isPrimary: true, pointerId: 10, pointerType: "touch", button: 0, buttons: 0, clientX: 80, clientY: 90 });
  assert.equal(page.told().length, countBeforeUp, "suppresses pointerup after long-press right-click");

  page.canvas.dispatch("pointerdown", { isPrimary: true, pointerId: 11, pointerType: "touch", button: 0, buttons: PRIMARY, clientX: 10, clientY: 10 });
  page.canvas.dispatch("pointermove", { isPrimary: true, pointerId: 11, pointerType: "touch", button: -1, buttons: PRIMARY, clientX: 40, clientY: 10 });
  page.advance(600);
  const secondaryCount = page.told().filter((entry) => entry[0] === "buttons" && entry[3] === SECONDARY).length;
  assert.equal(secondaryCount, 1, "dragging past slop cancels long-press right-click");
  page.canvas.dispatch("pointerup", { isPrimary: true, pointerId: 11, pointerType: "touch", button: 0, buttons: 0, clientX: 40, clientY: 10 });
  assert.deepEqual(page.told().at(-1), ["buttons", 40, 10, 0]);
});

