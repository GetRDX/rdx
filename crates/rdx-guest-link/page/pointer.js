// The picture's pointer: what the page tells the host when the person points, presses, scrolls or
// lets go. Where the pointer is goes as a position by default; ordinary desktop right- and
// middle-drags stay in absolute mode so the browser never flashes its pointer-lock banner. Only
// when the person explicitly enables relative / pointer-lock mode does a secondary or middle drag
// lock the cursor and send relative movement (docs/superpowers/specs/
// 2026-11-15-guest-pointer-lock-scope.md, §2.2 to §2.4). Moves come from `pointerrawupdate` where
// the browser fires it, since `pointermove` is held to the next animation frame.
//
// Every message is sealed under the next nonce and the host opens them in order, so a message is
// sealed only to be sent at once, and never one the page might not send.
const MOVE_FAST_MS = 8;
const MOVE_EVERY_MS = 16;
const MOTION_EVERY_MS = 8;
// Upper bound for adaptive reliable-input coalescing (`Motion` / `Wheel`) under datagram slot pressure.
const MOTION_PRESSURE_MAX_MS = 50;
// Back off once outbound WebSocket bytes exceed 512 B for unheld hover (caps 32 kbit/s return-link
// release backlog at <= 128 ms while avoiding stalls from ~25-45 B in-flight Shown ACKs), or
// 2048 B during active drags so ACK bursts never stall window drags or camera rotation.
const MAX_BUFFERED_BYTES = 512;
const MAX_DRAG_BUFFERED_BYTES = 2048;
// Chromium refuses a lock for this long after the person's Esc ended one (kEffectiveUserEscapeDuration).
const LOCK_PAUSE_MS = 1250;
// Window after pointer-lock acquisition during which Chromium can emit synthetic warp jumps.
const LOCK_SETTLE_MS = 100;
// Single-event movement delta limit during `LOCK_SETTLE_MS` to discard Chromium warp spikes.
const LOCK_SPIKE_LIMIT = 250;
// What the RDX app's Mac view counts a line of a wheel that is not precise as.
const PIXELS_PER_LINE = 40;
// The wire's buttons, the low three of the DOM's `buttons`: primary, secondary, middle.
const WIRE_BUTTONS = 0x07;
const SECONDARY_BUTTON = 0x02;
const SECONDARY_AND_MIDDLE = 0x06;
const MIDDLE_BUTTON = 1;
const WIRE_BUTTON_OF = [0x01, 0x04, 0x02];
const COUNT_TOLERANCE = 1e-9;
const LONG_PRESS_MS = 500;
const LONG_PRESS_SLOP_PX = 10;

// The picture's own pixels under a pointer event: the canvas is drawn at the window's size, so its
// cached box maps them back without forcing synchronous layout on hot pointer events.
function canvasPoint(pictureSize, event, rect) {
  const size = pictureSize();
  const x = rect.width === 0 ? 0 : Math.round(((event.clientX - rect.left) * size.width) / rect.width);
  const y = rect.height === 0 ? 0 : Math.round(((event.clientY - rect.top) * size.height) / rect.height);
  return {
    x: Math.max(0, Math.min(65535, x)),
    y: Math.max(0, Math.min(65535, y)),
  };
}

// The whole counts of a float sum, which keep their fraction behind.
function whole(sum) {
  return Math.trunc(sum + Math.sign(sum) * COUNT_TOLERANCE);
}

// The most of a sum one message carries. `|| 0` turns a negative zero into zero.
function counts(sum, limit) {
  return Math.max(-limit, Math.min(limit, whole(sum))) || 0;
}

// What an event reports of the pointer's movement.
function movementOf(event) {
  return { x: Number(event.movementX) || 0, y: Number(event.movementY) || 0 };
}

// The moves the browser folded into an event, one entry each and in order; none when it gives no list.
function coalescedOf(event) {
  return typeof event.getCoalescedEvents === "function" ? event.getCoalescedEvents() : [];
}

// What a raw move moved: the sum of the moves the browser folded into it. A raw move that was
// coalesced can report 0 of its own while its entries add up to the whole.
function rawMovement(event) {
  const list = coalescedOf(event);
  if (list.length === 0) return movementOf(event);
  const sum = { x: 0, y: 0 };
  for (const entry of list) {
    const part = movementOf(entry);
    sum.x += part.x;
    sum.y += part.y;
  }
  return sum;
}

// A refused pointer lock is not an error here: the drag goes on as movement the browser reports
// without a lock, and the page says nothing (scope §2.2).
function ignoreRefusal() {}

export function createPointer({
  canvas,
  pictureSize = () => ({ width: canvas.width, height: canvas.height }),
  current,
  isOver,
  isShowing,
  maxMotion,
  maxWheel,
  hasLocalCursor,
  onInput = () => {},
  longPressMs = LONG_PRESS_MS,
}) {
  let held = 0;
  let masked = 0;
  let isRelativeEnabled = false;
  let isRelative = false;
  let wantsLock = false;
  let hasAskedToExit = false;
  let lockEndedAt = null;
  let lockAcquiredAt = null;
  let discardFirstLockedMove = false;
  let queuedMove = null;
  let hasRawMove = false;
  let hasSeenRaw = false;
  const makeUp = { isOpen: false, raw: null, entry: null, rawX: 0, rawY: 0, rawCount: 0 };
  const moved = { x: 0, y: 0 };
  const scrolled = { x: 0, y: 0 };
  let timer = null;
  let lastSentAt = null;
  let lastPoint = null;
  let cachedRect = null;
  const activeTouches = new Map();
  let isTouchScrolling = false;
  let touchScrollCentroid = null;
  let longPressTimer = null;
  let longPressPointerId = null;
  let longPressStart = null;
  let longPressTriggered = false;

  function cancelLongPress() {
    if (longPressTimer !== null) {
      clearTimeout(longPressTimer);
      longPressTimer = null;
    }
    longPressPointerId = null;
    longPressStart = null;
  }

  function clearTouchState() {
    cancelLongPress();
    activeTouches.clear();
    isTouchScrolling = false;
    touchScrollCentroid = null;
    longPressTriggered = false;
  }

  function centroidOfTouches() {
    if (activeTouches.size < 2) return null;
    let sumX = 0;
    let sumY = 0;
    for (const pt of activeTouches.values()) {
      sumX += pt.x;
      sumY += pt.y;
    }
    return { x: sumX / activeTouches.size, y: sumY / activeTouches.size };
  }

  function rectOf() {
    if (cachedRect === null) {
      cachedRect = canvas.getBoundingClientRect();
    }
    return cachedRect;
  }

  function invalidateRect() {
    cachedRect = null;
  }

  function sendableSession() {
    const session = current();
    if (!session || isOver(session) || !session.isGranted || !session.tab || session.socket.readyState !== WebSocket.OPEN) {
      return null;
    }
    return session;
  }

  function hasReliablePending() {
    return (isRelative && (whole(moved.x) !== 0 || whole(moved.y) !== 0))
      || whole(scrolled.x) !== 0
      || whole(scrolled.y) !== 0;
  }

  function hasPending() {
    return hasReliablePending() || (!isRelative && queuedMove !== null);
  }

  function clearPending() {
    clearTimeout(timer);
    timer = null;
    queuedMove = null;
    moved.x = 0;
    moved.y = 0;
    scrolled.x = 0;
    scrolled.y = 0;
  }

  function exitLock() {
    if (document.pointerLockElement !== canvas) return;
    hasAskedToExit = true;
    document.exitPointerLock();
  }

  function sendButtons(session, x, y, buttons) {
    if (session.lane && typeof session.tab.datagramPointerButtons === "function") {
      session.lane.sendPointerButtons(x, y, buttons);
    } else {
      session.socket.send(session.tab.pointerButtons(x, y, buttons));
    }
    lastPoint = { x, y };
  }

  function sendMotion(session, dx, dy, buttons) {
    if (session.lane && typeof session.tab.datagramMotion === "function") {
      session.lane.sendMotion(dx, dy, buttons);
    } else {
      session.socket.send(session.tab.motion(dx, dy, buttons));
    }
  }

  function sendMotionChunk(session) {
    const limit = maxMotion();
    const dx = counts(moved.x, limit);
    const dy = counts(moved.y, limit);
    if (dx === 0 && dy === 0) return false;
    sendMotion(session, dx, dy, held);
    moved.x -= dx;
    moved.y -= dy;
    return true;
  }

  function sendWheelChunk(session) {
    const limit = maxWheel();
    const dx = counts(scrolled.x, limit);
    const dy = counts(scrolled.y, limit);
    if (dx === 0 && dy === 0) return false;
    if (session.lane && typeof session.tab.datagramWheel === "function") {
      session.lane.sendWheel(dx, dy);
    } else {
      session.socket.send(session.tab.wheel(dx, dy));
    }
    scrolled.x -= dx;
    scrolled.y -= dy;
    return true;
  }

  // Whether an incoming delta reverses direction against a non-zero pending whole count on either axis.
  function reverses(pending, dx, dy) {
    const px = whole(pending.x);
    const py = whole(pending.y);
    return (px > 0 && dx < 0) || (px < 0 && dx > 0) || (py > 0 && dy < 0) || (py < 0 && dy > 0);
  }

  // Adaptive cadence for reliable datagram inputs (`Motion` and `Wheel`): stays at crisp 8 ms on
  // clean low-RTT links, and widens only when the datagram input lane reports reliable slot pressure.
  function reliableCadenceMs(session) {
    if (typeof session?.tab?.datagramInputCadenceMs === "function") {
      const cadence = Number(session.tab.datagramInputCadenceMs());
      return Number.isFinite(cadence) && cadence > 0 ? cadence : MOTION_EVERY_MS;
    }
    const pressure = session?.tab?.datagramInputPressure?.();
    if (!pressure || typeof pressure !== "object") return MOTION_EVERY_MS;
    const cap = Number(pressure.outstandingCap);
    if (!Number.isFinite(cap) || cap <= 0) return MOTION_EVERY_MS;
    const inFlight = Number(pressure.reliableInFlight) || 0;
    const waiting = Number(pressure.reliableWaiting) || 0;
    const srttMs = (Number(pressure.srttUs) || 0) / 1000;
    const srttPaced = srttMs > 0 ? srttMs / (cap * 0.75) : 0;
    if (waiting > 0) {
      const waitingPaced = MOTION_EVERY_MS * 2 + waiting * 2;
      return Math.min(MOTION_PRESSURE_MAX_MS, Math.max(srttPaced, waitingPaced));
    }
    if (inFlight >= cap * 0.5 && srttPaced > MOTION_EVERY_MS) {
      return Math.min(MOTION_PRESSURE_MAX_MS, srttPaced);
    }
    return MOTION_EVERY_MS;
  }

  function canFlushImmediate(session) {
    if (session?.lane?.canSendInput?.()) return true;
    const buffered = session?.socket?.bufferedAmount ?? 0;
    const maxBuffered = held !== 0 ? MAX_DRAG_BUFFERED_BYTES : MAX_BUFFERED_BYTES;
    return buffered <= maxBuffered;
  }

  function flushPendingFor(session) {
    clearTimeout(timer);
    timer = null;
    let hasSent = false;
    if (isRelative) {
      while (sendMotionChunk(session)) hasSent = true;
    } else if (queuedMove) {
      sendButtons(session, queuedMove.x, queuedMove.y, held);
      queuedMove = null;
      hasSent = true;
    }
    while (sendWheelChunk(session)) hasSent = true;
    if (hasSent) lastSentAt = performance.now();
  }

  // Everything pending goes immediately before a key transition so modifier chords (Ctrl+scroll,
  // Shift+drag) and hotkeys can never overtake coalesced pointer motion or wheel deltas.
  function flushPending() {
    if (!hasPending()) return;
    const session = sendableSession();
    if (!session || document.visibilityState !== "visible") {
      clearPending();
      return;
    }
    flushPendingFor(session);
  }

  // Everything pending goes before a button changes, at once, whatever the rate and the socket's
  // buffer: a click lands after the turn made before it. A position the press or release carries
  // anew is dropped.
  function sendPendingBeforeChange(session) {
    clearTimeout(timer);
    timer = null;
    queuedMove = null;
    if (isRelative) while (sendMotionChunk(session));
    while (sendWheelChunk(session));
  }

  // The movement and the wheel that wait, one message of each at most per turn, paced as the mode
  // is paced, and a position in absolute mode.
  function pump() {
    clearTimeout(timer);
    timer = null;
    if (!hasPending()) return;
    const cur = current();
    const usesDatagrams = Boolean(cur?.lane?.canSendInput?.());
    const buffered = usesDatagrams ? 0 : (cur?.socket?.bufferedAmount ?? 0);
    const isLocalCursor = Boolean(hasLocalCursor?.());
    const isDragging = held !== 0;
    // Keep 8 ms (125 Hz) in relative mode and during active drags (`held !== 0`) so window drags
    // and camera rotation never beat against 60 Hz host capture; coalesce at 16 ms only for unheld
    // hover when the 0 ms local OS cursor is active or outbound bytes are draining. On datagrams,
    // reliable `Motion` / `Wheel` deltas stay at 8 ms on clean links and widen adaptively only
    // when the input lane reports reliable slot pressure.
    const baseEvery = isRelative
      ? MOTION_EVERY_MS
      : (isDragging ? MOVE_FAST_MS : (buffered > 0 || isLocalCursor ? MOVE_EVERY_MS : MOVE_FAST_MS));
    const every = usesDatagrams && hasReliablePending() ? reliableCadenceMs(cur) : baseEvery;
    const maxBuffered = isDragging ? MAX_DRAG_BUFFERED_BYTES : MAX_BUFFERED_BYTES;
    const remaining = lastSentAt === null ? 0 : every - (performance.now() - lastSentAt);
    if (remaining > 0 || (!usesDatagrams && buffered > maxBuffered)) {
      timer = setTimeout(pump, Math.ceil(remaining > 0 ? remaining : every));
      return;
    }
    const session = sendableSession();
    if (!session || document.visibilityState !== "visible") {
      clearPending();
      return;
    }
    let hasSent = false;
    if (isRelative) {
      hasSent = sendMotionChunk(session);
    } else if (queuedMove) {
      sendButtons(session, queuedMove.x, queuedMove.y, held);
      queuedMove = null;
      hasSent = true;
    }
    hasSent = sendWheelChunk(session) || hasSent;
    if (hasSent) lastSentAt = performance.now();
    if (hasPending()) timer = setTimeout(pump, Math.ceil(every));
  }

  function leaveRelative() {
    isRelative = false;
    moved.x = 0;
    moved.y = 0;
    wantsLock = false;
    lockAcquiredAt = null;
    discardFirstLockedMove = false;
    exitLock();
  }

  function askForLock() {
    if (typeof canvas.requestPointerLock !== "function") return;
    if (lockEndedAt !== null && performance.now() - lockEndedAt < LOCK_PAUSE_MS) return;
    wantsLock = true;
    // Use standard OS-scaled pointer lock (never `unadjustedMovement: true`) so high-DPI gaming
    // mice don't stream raw sensor counts 4x-8x faster than normal desktop sensitivity.
    Promise.resolve(canvas.requestPointerLock()).catch(ignoreRefusal);
  }

  function isLockWarpSpike(movement) {
    return lockAcquiredAt !== null
      && performance.now() - lockAcquiredAt <= LOCK_SETTLE_MS
      && (Math.abs(movement.x) > LOCK_SPIKE_LIMIT || Math.abs(movement.y) > LOCK_SPIKE_LIMIT);
  }

  function shouldDiscardLockedMove(movement) {
    if (discardFirstLockedMove) {
      discardFirstLockedMove = false;
      makeUp.isOpen = false;
      return true;
    }
    if (isLockWarpSpike(movement)) {
      makeUp.isOpen = false;
      return true;
    }
    return false;
  }

  // The buttons held become `next`. Starts relative mode only when explicitly opted in and the
  // press adds the secondary or the middle button of a mouse to a host that takes movement.
  function changeButtons(session, event, next) {
    sendPendingBeforeChange(session);
    if (isRelative) {
      sendMotion(session, 0, 0, next);
      held = next;
      if (next === 0) leaveRelative();
      rearmFirstMove();
      return;
    }
    const startsRelative = isRelativeEnabled
      && (next & ~held & SECONDARY_AND_MIDDLE) !== 0
      && event.pointerType === "mouse"
      && session.tab.offersPointer()
      && isShowing();
    const point = canvasPoint(pictureSize, event, rectOf());
    sendButtons(session, point.x, point.y, next);
    held = next;
    if (startsRelative) {
      isRelative = true;
      askForLock();
    }
    rearmFirstMove();
  }

  function rearmFirstMove() {
    makeUp.isOpen = true;
    makeUp.raw = null;
    makeUp.entry = null;
    makeUp.rawX = 0;
    makeUp.rawY = 0;
    makeUp.rawCount = 0;
  }

  // A raw move after a change, until the first move has been made up: the first of them is the one
  // that can come short, and the sum of them is what a pointermove without a list is measured
  // against. A pointermove that came first and waits for the first raw move is made up now.
  function noteRawMove(event, movement) {
    if (makeUp.rawCount === 0) {
      const list = coalescedOf(event);
      makeUp.raw = movementOf(list.length > 0 ? list[0] : event);
    }
    makeUp.rawCount += 1;
    makeUp.rawX += movement.x;
    makeUp.rawY += movement.y;
    if (makeUp.entry !== null) completeMakeUp();
  }

  function completeMakeUp() {
    moved.x += makeUp.entry.x - makeUp.raw.x;
    moved.y += makeUp.entry.y - makeUp.raw.y;
    makeUp.isOpen = false;
  }

  // The first pointermove after a change, once the browser fires raw moves. Its first coalesced
  // entry is the move the first raw move reported: made up at once if that raw move came before,
  // else when it comes. Without a list its own movement is the whole of the raw moves and the lack,
  // and nothing is made up when no raw move came before it.
  function noteFirstMove(event) {
    const list = coalescedOf(event);
    if (list.length > 0) {
      makeUp.entry = movementOf(list[0]);
      if (makeUp.rawCount > 0) completeMakeUp();
      return;
    }
    makeUp.isOpen = false;
    if (makeUp.rawCount === 0) return;
    const own = movementOf(event);
    moved.x += own.x - makeUp.rawX;
    moved.y += own.y - makeUp.rawY;
  }

  // A move: `movement` in relative mode, the position otherwise, sent as paced.
  function takeMove(event, movement) {
    if (isRelative) {
      if (reverses(moved, movement.x, movement.y)) {
        const session = sendableSession();
        if (session && canFlushImmediate(session)) flushPendingFor(session);
      }
      moved.x += movement.x;
      moved.y += movement.y;
    } else {
      queuedMove = canvasPoint(pictureSize, event, rectOf());
    }
    if (timer === null) pump();
  }

  // Absolute mode reads the DOM's `buttons` whole: an edge sets the buttons held to what it shows
  // less the masked ones, and a plain move can recover a lost release but never invents a press.
  function absoluteNext(event, isChange) {
    const physical = event.buttons & WIRE_BUTTONS;
    masked &= physical;
    // A press proves its button went down afresh, so it is no longer the one being ignored: the
    // release that ended the old press may never have reached the page.
    if (event.type === "pointerdown" || (event.type === "pointermove" && event.button >= 0)) {
      masked &= ~(WIRE_BUTTON_OF[event.button] ?? 0);
    }
    if (!isChange) return held & physical;
    return event.type === "pointercancel" ? 0 : physical & ~masked;
  }

  // While relative, `buttons` is not read as a whole (#784): a locked move's `buttons` on Windows
  // Chrome lacks a press made before the lock, so a plain move changes nothing and an edge changes
  // only the button it names. A lost release is then the lock's end, a blur's or a hidden page's
  // to recover.
  function relativeNext(event, isChange) {
    if (!isChange) return held;
    if (event.type === "pointercancel") return 0;
    const bit = WIRE_BUTTON_OF[event.button] ?? 0;
    masked &= ~bit;
    const isPress = event.type === "pointerdown"
      || (event.type === "pointermove" && (event.buttons & bit) !== 0);
    return isPress ? held | bit : held & ~bit;
  }

  function handleTouchPointer(event) {
    const touchId = event.pointerId ?? 0;
    const x = Number(event.clientX) || 0;
    const y = Number(event.clientY) || 0;
    if (event.type === "pointerdown") {
      activeTouches.set(touchId, { x, y });
      if (activeTouches.size >= 2) {
        cancelLongPress();
        longPressTriggered = false;
        if (!isTouchScrolling) {
          isTouchScrolling = true;
          const session = sendableSession();
          if (held !== 0 && session && document.visibilityState === "visible") {
            sendPendingBeforeChange(session);
            const pt = canvasPoint(pictureSize, event, rectOf());
            sendButtons(session, pt.x, pt.y, 0);
            held = 0;
          }
        }
        touchScrollCentroid = centroidOfTouches();
        return true;
      }
      if (event.isPrimary) {
        cancelLongPress();
        longPressTriggered = false;
        longPressPointerId = touchId;
        longPressStart = { x, y };
        if (longPressMs > 0) {
          const startedId = touchId;
          const startPos = { x, y };
          longPressTimer = setTimeout(() => {
            longPressTimer = null;
            if (isTouchScrolling || activeTouches.size !== 1 || !activeTouches.has(startedId)) return;
            const session = sendableSession();
            if (!session || document.visibilityState !== "visible") return;
            longPressTriggered = true;
            sendPendingBeforeChange(session);
            const pt = canvasPoint(pictureSize, { clientX: startPos.x, clientY: startPos.y }, rectOf());
            if (held !== 0) {
              sendButtons(session, pt.x, pt.y, 0);
              held = 0;
            }
            sendButtons(session, pt.x, pt.y, SECONDARY_BUTTON);
            sendButtons(session, pt.x, pt.y, 0);
            onInput();
          }, longPressMs);
        }
      }
      return false;
    }
    if (event.type === "pointermove") {
      if (activeTouches.has(touchId)) {
        activeTouches.set(touchId, { x, y });
      }
      if (isTouchScrolling) {
        const nextCentroid = centroidOfTouches();
        if (touchScrollCentroid && nextCentroid) {
          const dx = touchScrollCentroid.x - nextCentroid.x;
          const dy = touchScrollCentroid.y - nextCentroid.y;
          touchScrollCentroid = nextCentroid;
          const session = sendableSession();
          if (session && session.tab.offersPointer() && document.visibilityState === "visible" && (dx !== 0 || dy !== 0)) {
            onInput();
            if (reverses(scrolled, dx, dy) && canFlushImmediate(session)) {
              flushPendingFor(session);
            }
            scrolled.x += dx;
            scrolled.y += dy;
            if (timer === null) pump();
          }
        }
        return true;
      }
      if (longPressTriggered) return true;
      if (longPressTimer !== null && touchId === longPressPointerId && longPressStart) {
        if (Math.hypot(x - longPressStart.x, y - longPressStart.y) > LONG_PRESS_SLOP_PX) {
          cancelLongPress();
        }
      }
      return false;
    }
    activeTouches.delete(touchId);
    if (touchId === longPressPointerId) cancelLongPress();
    if (isTouchScrolling) {
      if (activeTouches.size < 2) touchScrollCentroid = null;
      if (activeTouches.size === 0) isTouchScrolling = false;
      return true;
    }
    if (longPressTriggered) {
      if (activeTouches.size === 0) longPressTriggered = false;
      return true;
    }
    return false;
  }

  function onPointer(event) {
    if (event.pointerType === "touch" && handleTouchPointer(event)) return;
    if (!event.isPrimary) return;
    const move = event.type === "pointermove" ? claimMove() : null;
    const isChange = event.type !== "pointermove" || event.button >= 0;
    const next = isRelative ? relativeNext(event, isChange) : absoluteNext(event, isChange);
    const session = sendableSession();
    if (!session || document.visibilityState !== "visible") return;
    onInput();
    if (event.type === "pointerdown") {
      canvas.setPointerCapture(event.pointerId);
      if (event.button === MIDDLE_BUTTON) event.preventDefault();
    }
    if (next !== held) {
      changeButtons(session, event, next);
      return;
    }
    if (move) sumMove(event, move);
  }

  function claimMove() {
    const move = { isCovered: hasRawMove };
    hasRawMove = false;
    return move;
  }

  function sumMove(event, move) {
    if (!isRelative) {
      if (!move.isCovered) takeMove(event, movementOf(event));
    } else if (!hasSeenRaw) {
      makeUp.isOpen = false;
      const movement = movementOf(event);
      if (shouldDiscardLockedMove(movement)) return;
      takeMove(event, movement);
    } else if (discardFirstLockedMove) {
      makeUp.isOpen = false;
    } else if (makeUp.isOpen && makeUp.entry === null) {
      if (isLockWarpSpike(movementOf(event))) {
        makeUp.isOpen = false;
        return;
      }
      noteFirstMove(event);
      if (timer === null) pump();
    }
  }

  function onRawMove(event) {
    if (!event.isPrimary) return;
    if (event.pointerType === "touch" && (isTouchScrolling || longPressTriggered)) return;
    hasRawMove = true;
    hasSeenRaw = true;
    if (!isRelative && (held & event.buttons & WIRE_BUTTONS) !== held) return;
    const session = sendableSession();
    if (!session || document.visibilityState !== "visible") return;
    onInput();
    if (isRelative) {
      const movement = rawMovement(event);
      if (shouldDiscardLockedMove(movement)) return;
      if (makeUp.isOpen) noteRawMove(event, movement);
      takeMove(event, movement);
    } else {
      takeMove(event, null);
    }
  }

  function onWheel(event) {
    const session = sendableSession();
    if (!session || !session.tab.offersPointer() || document.visibilityState !== "visible") return;
    onInput();
    event.preventDefault();
    let unit = 1;
    if (event.deltaMode === 1) unit = PIXELS_PER_LINE;
    if (event.deltaMode === 2) unit = pictureSize().height;
    const dx = event.deltaX * unit;
    const dy = event.deltaY * unit;
    if (reverses(scrolled, dx, dy) && canFlushImmediate(session)) {
      flushPendingFor(session);
    }
    scrolled.x += dx;
    scrolled.y += dy;
    if (timer === null) pump();
  }

  function leave() {
    const session = sendableSession();
    if (held !== 0 && session) {
      sendPendingBeforeChange(session);
      if (isRelative) {
        sendMotion(session, 0, 0, 0);
      } else if (lastPoint) {
        sendButtons(session, lastPoint.x, lastPoint.y, 0);
      }
    }
    reset();
  }

  function letGo() {
    const session = sendableSession();
    if (held === 0 || !session) return;
    const point = queuedMove ?? lastPoint;
    sendPendingBeforeChange(session);
    if (isRelative) {
      sendMotion(session, 0, 0, 0);
    } else if (point) {
      sendButtons(session, point.x, point.y, 0);
    }
    masked |= held;
    held = 0;
    if (isRelative) leaveRelative();
  }

  function reset() {
    clearTouchState();
    clearPending();
    masked |= held;
    held = 0;
    lastSentAt = null;
    lastPoint = null;
    leaveRelative();
  }

  // The lock ended or began. Esc ends it with no key for the page to see, and the page then lets
  // every button go, goes back to positions and ignores the releases that follow.
  function onLockChange() {
    if (document.pointerLockElement === canvas) {
      if (!wantsLock) {
        exitLock();
        return;
      }
      // Reset makeUp across the unlocked -> locked transition so pre-lock CSS-px moves and
      // post-lock deltas never mix, and discard the first post-lock move / Chromium warp spikes.
      lockAcquiredAt = performance.now();
      discardFirstLockedMove = true;
      rearmFirstMove();
      makeUp.isOpen = false;
      return;
    }
    if (hasAskedToExit) {
      hasAskedToExit = false;
      return;
    }
    lockEndedAt = performance.now();
    wantsLock = false;
    if (!isRelative) return;
    const session = sendableSession();
    if (session) {
      sendPendingBeforeChange(session);
      sendMotion(session, 0, 0, 0);
    }
    masked |= held;
    held = 0;
    leaveRelative();
  }

  for (const type of ["pointerdown", "pointermove", "pointerup", "pointercancel"]) {
    canvas.addEventListener(type, onPointer);
  }
  canvas.addEventListener("pointerrawupdate", onRawMove);
  canvas.addEventListener("contextmenu", (event) => {
    const session = current();
    if (session && !isOver(session) && session.isGranted) event.preventDefault();
  });
  canvas.addEventListener("wheel", onWheel, { passive: false });
  document.addEventListener("pointerlockchange", onLockChange);
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState !== "visible") leave();
  });
  window.addEventListener("blur", leave);
  window.addEventListener("resize", invalidateRect);
  document.addEventListener("fullscreenchange", invalidateRect);
  if (typeof ResizeObserver === "function") {
    try {
      const resizeObserver = new ResizeObserver(invalidateRect);
      resizeObserver.observe(canvas);
    } catch (_error) {
    }
  }

  function setRelativeMode(enabled) {
    const next = Boolean(enabled);
    if (next === isRelativeEnabled) return;
    isRelativeEnabled = next;
    if (!next && isRelative) {
      const session = sendableSession();
      if (session && held !== 0) {
        sendPendingBeforeChange(session);
        sendMotion(session, 0, 0, 0);
        masked |= held;
        held = 0;
      }
      leaveRelative();
    }
  }

  return {
    flushPending,
    letGo,
    reset,
    invalidateRect,
    setRelativeMode,
    isRelativeMode: () => isRelativeEnabled,
  };
}

// Strict allowlist of CSS cursor keywords matching `rdx_guest::CursorKeyword` (codes 0..=14).
const CURSOR_KEYWORDS = Object.freeze([
  "default",
  "text",
  "pointer",
  "crosshair",
  "ew-resize",
  "ns-resize",
  "nesw-resize",
  "nwse-resize",
  "move",
  "grab",
  "grabbing",
  "wait",
  "progress",
  "not-allowed",
  "none",
]);
const CURSOR_KEYWORD_SET = new Set(CURSOR_KEYWORDS);
const PNG_SIGNATURE = [137, 80, 78, 71, 13, 10, 26, 10];
const MAX_CURSOR_SHAPES = 32;
const MAX_CURSOR_PIXELS = 256;
const MAX_CURSOR_CSS_PIXELS = 128;
const MAX_CURSOR_SCALE = 4;
const MIN_CURSOR_PNG_BYTES = 33;
const MAX_CURSOR_PNG_BYTES = 32 * 1024;

function hasPngSignature(bytes) {
  if (!(bytes instanceof Uint8Array) || bytes.length < MIN_CURSOR_PNG_BYTES || bytes.length > MAX_CURSOR_PNG_BYTES) {
    return false;
  }
  for (let i = 0; i < PNG_SIGNATURE.length; i += 1) {
    if (bytes[i] !== PNG_SIGNATURE[i]) return false;
  }
  return true;
}

/// Manages 0 ms local OS cursor shapes exclusively on `<canvas id="c">` (never on `body`, the
/// toolbar, or dialogs) with a 32-shape LRU of `blob:` PNG object URLs and deterministic
/// `URL.revokeObjectURL` cleanup on eviction and session reset.
export function createCursor({
  canvas,
  createObjectURL = (blob) => globalThis.URL?.createObjectURL?.(blob) ?? null,
  revokeObjectURL = (url) => globalThis.URL?.revokeObjectURL?.(url),
  supportsImageSet = () => typeof globalThis.CSS?.supports !== "function"
    || globalThis.CSS.supports("cursor", 'image-set(url("blob:x") 2x) 0 0, auto'),
  maxShapes = MAX_CURSOR_SHAPES,
}) {
  const cache = new Map();
  let active = false;
  let applied = "";

  function setCanvasCursor(value) {
    if (applied === value) return;
    applied = value;
    canvas.style.cursor = value;
  }

  function revoke(url) {
    try {
      revokeObjectURL(url);
    } catch (_error) {
      // Ignore already-revoked or unsupported URLs in test environments.
    }
  }

  function activate() {
    active = true;
  }

  function keyword(codeOrName) {
    const css = typeof codeOrName === "number"
      ? (CURSOR_KEYWORDS[codeOrName] ?? "default")
      : (typeof codeOrName === "string" && CURSOR_KEYWORD_SET.has(codeOrName) ? codeOrName : "default");
    active = true;
    setCanvasCursor(css);
  }

  function hidden() {
    active = true;
    setCanvasCursor("none");
  }

  function shape({ id, width, height, hotspotX, hotspotY, scale, png }) {
    if (
      !Number.isInteger(id) || id <= 0
      || !Number.isInteger(scale) || scale < 1 || scale > MAX_CURSOR_SCALE
      || !Number.isInteger(width) || width < 1 || width > MAX_CURSOR_PIXELS
      || !Number.isInteger(height) || height < 1 || height > MAX_CURSOR_PIXELS
      || !hasPngSignature(png)
    ) {
      return false;
    }
    const cssWidth = Math.ceil(width / scale);
    const cssHeight = Math.ceil(height / scale);
    if (cssWidth > MAX_CURSOR_CSS_PIXELS || cssHeight > MAX_CURSOR_CSS_PIXELS) {
      return false;
    }
    const rawHx = Number.isFinite(hotspotX) ? Math.round(hotspotX / scale) : 0;
    const rawHy = Number.isFinite(hotspotY) ? Math.round(hotspotY / scale) : 0;
    const hx = Math.max(0, Math.min(cssWidth - 1, rawHx));
    const hy = Math.max(0, Math.min(cssHeight - 1, rawHy));

    const url = createObjectURL(new Blob([png], { type: "image/png" }));
    if (typeof url !== "string" || !url.startsWith("blob:")) {
      if (typeof url === "string") revoke(url);
      return false;
    }

    if (cache.has(id)) {
      const prev = cache.get(id);
      cache.delete(id);
      revoke(prev.url);
    }
    while (cache.size >= maxShapes) {
      const oldestKey = cache.keys().next().value;
      const oldest = cache.get(oldestKey);
      cache.delete(oldestKey);
      revoke(oldest.url);
    }

    const css = scale > 1 && supportsImageSet()
      ? `image-set(url("${url}") ${scale}x) ${hx} ${hy}, auto`
      : `url("${url}") ${hx} ${hy}, auto`;
    cache.set(id, { url, css });
    active = true;
    setCanvasCursor(css);
    return true;
  }

  function use(id) {
    active = true;
    const entry = cache.get(id);
    if (!entry) {
      setCanvasCursor("default");
      return false;
    }
    cache.delete(id);
    cache.set(id, entry);
    setCanvasCursor(entry.css);
    return true;
  }

  function reset() {
    active = false;
    for (const entry of cache.values()) {
      revoke(entry.url);
    }
    cache.clear();
    setCanvasCursor("");
  }

  return {
    activate,
    keyword,
    hidden,
    shape,
    use,
    reset,
    isActive: () => active,
    cacheSize: () => cache.size,
  };
}
