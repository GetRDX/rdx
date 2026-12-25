// The pill's show and hide machine, the same rules as the native viewers' toolbar
// (`crates/rdx-viewer-core/src/facade/toolbar.rs`): shown until the first picture, peeks for
// four seconds after it, hides 600 ms after the pointer leaves the pill and its margin, and
// comes back when the pointer rests 80 ms at the top edge near the centre or is over the anchor.
// It never hides while a button is held, while a popover is open, or before a picture.
//
// Time comes from the page (`performance.now()` milliseconds) and nothing here starts a clock:
// `nextDeadline` says when a tick could change anything, so the page keeps one timer, and none
// while the pill is hidden and the pointer is still.

const PEEK_MS = 4000;
const AWAY_MS = 600;
const DWELL_MS = 80;
const NEAR_PX = 24;
const BAND_HEIGHT = 2;
const BAND_MIN_HALF_WIDTH = 160;
const BAND_HALF_WIDTH_SHARE = 0.2;
const ANCHOR_WIDTH = 28;
const ANCHOR_HEIGHT = 14;

/// `onChange(isShown)` runs after a call that showed or hid the pill, once the machine has
/// settled.
export function createToolbar({ onChange }) {
  let now = 0;
  let shown = true;
  let isPresenting = false;
  let hasPresented = false;
  let isPinned = false;
  let isInteracting = false;
  let isButtonHeld = false;
  let at = null;
  let bounds = null;
  let dwell = null;
  let away = null;
  let peek = null;
  let isOverAnchor = false;
  let micActiveIndicator = false;

  const holdsUp = () => !isPresenting || isPinned || isInteracting;

  function isNear() {
    const nearPill =
      bounds !== null &&
      at !== null &&
      at.x >= bounds.left - NEAR_PX &&
      at.x <= bounds.right + NEAR_PX &&
      at.y >= bounds.top - NEAR_PX &&
      at.y <= bounds.bottom + NEAR_PX;
    return nearPill || isOverAnchor;
  }

  const isPeeking = () => peek !== null && now - peek < PEEK_MS;

  function show(next) {
    shown = next;
  }

  function reconcile() {
    if (holdsUp()) {
      away = null;
      if (!isButtonHeld) {
        show(true);
      }
      return;
    }
    if (isButtonHeld || (shown && isNear())) {
      away = null;
      return;
    }
    const peeking = isPeeking();
    const rested = dwell !== null && now - dwell >= DWELL_MS;
    // The anchor reveals at once: it is there to be aimed at, not passed over.
    if (peeking || rested || isOverAnchor) {
      show(true);
      if (rested) {
        dwell = null;
      }
    }
    if (!shown) {
      return;
    }
    if (isNear()) {
      away = null;
      return;
    }
    away ??= now;
    if (!peeking && now - away >= AWAY_MS) {
      show(false);
      away = null;
    }
  }

  function update(time, change) {
    const before = shown;
    now = Math.max(now, time);
    change();
    reconcile();
    if (shown !== before) {
      onChange(shown);
    }
  }

  return {
    isShown: () => shown,

    setMicActive(active) {
      micActiveIndicator = Boolean(active);
    },

    micActiveIndicator: () => micActiveIndicator,

    /// The pill's rectangle in the page's pixels. Keep it current while the pill can be shown.
    setBounds(rect) {
      bounds = rect;
    },

    /// The pointer in the page's pixels, `width` the page's width, and whether a button is down.
    pointer(x, y, width, held, time) {
      update(time, () => {
        isButtonHeld = held;
        const valid = [x, y, width].every(Number.isFinite) && width > 0 && x >= 0 && x <= width && y >= 0;
        at = valid ? { x, y } : null;
        const anchorLeft = width / 2 - ANCHOR_WIDTH / 2;
        isOverAnchor =
          valid &&
          isPresenting &&
          x >= anchorLeft &&
          x <= anchorLeft + ANCHOR_WIDTH &&
          y <= ANCHOR_HEIGHT;
        const inBand =
          valid &&
          y <= BAND_HEIGHT &&
          Math.abs(x - width / 2) <= Math.max(BAND_MIN_HALF_WIDTH, width * BAND_HALF_WIDTH_SHARE);
        if (!shown && !held && inBand) {
          dwell ??= now;
        } else {
          dwell = null;
        }
      });
    },

    /// The pointer left the page, or a finger was lifted.
    leave(time) {
      update(time, () => {
        isButtonHeld = false;
        at = null;
        isOverAnchor = false;
        dwell = null;
      });
    },

    /// Whether the session shows a picture. The first time it does, the pill peeks.
    presenting(is, time) {
      update(time, () => {
        isPresenting = is;
        if (is && !hasPresented) {
          hasPresented = true;
          peek = now;
        }
      });
    },

    /// Whether a popover (or keyboard focus on the pill) is open.
    interactionOpen(is, time) {
      update(time, () => {
        isInteracting = is;
      });
    },

    /// A tap on the anchor holds the pill up until the picture is touched.
    pin(is, time) {
      update(time, () => {
        isPinned = is;
      });
    },

    /// A press reached the remote desktop: the pill lets go unless a popover holds it.
    desktopClick(time) {
      update(time, () => {
        peek = null;
        dwell = null;
        isPinned = false;
        if (!holdsUp()) {
          show(false);
          away = null;
        }
      });
    },

    tick(time) {
      update(time, () => {});
    },

    /// When a `tick` could next change the pill, in the same milliseconds, or null when only
    /// the pointer or a call can.
    nextDeadline() {
      if (holdsUp() || isButtonHeld) {
        return null;
      }
      if (!shown) {
        return dwell === null ? null : dwell + DWELL_MS;
      }
      if (isNear()) {
        return null;
      }
      const hideAt = (away ?? now) + AWAY_MS;
      return isPeeking() ? Math.max(hideAt, peek + PEEK_MS) : hideAt;
    },
  };
}
