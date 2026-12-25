const DEBOUNCE_MS = 250;
// The resolution slider's own limits, so a fitted request is always one the person could have chosen.
const SCALE_STEP_PERMILLE = 50;
const SCALE_MIN_PERMILLE = 100;
const SCALE_FULL_PERMILLE = 1000;

const copy = (value) => ({ ...value });
const isSize = (value) => Number.isFinite(value) && value > 0;

// The scale, in thousandths of the source's size, at which a picture is encoded with at least the
// pixels it is shown in (shown sizes are device pixels). Rounded up to the slider's step so a
// window drag does not change the request on every pixel; without both sizes there is no fit.
export function fitScale({ nativeWidth, nativeHeight, shownWidth, shownHeight }) {
  if (![nativeWidth, nativeHeight, shownWidth, shownHeight].every(isSize)) return SCALE_FULL_PERMILLE;
  const needed = Math.ceil(Math.max((shownWidth * SCALE_FULL_PERMILLE) / nativeWidth, (shownHeight * SCALE_FULL_PERMILLE) / nativeHeight));
  const stepped = Math.ceil(needed / SCALE_STEP_PERMILLE) * SCALE_STEP_PERMILLE;
  return Math.min(SCALE_FULL_PERMILLE, Math.max(SCALE_MIN_PERMILLE, stepped));
}

// A rate below this is a throttled or hidden page, never a display: it must not slow the stream.
const MIN_DISPLAY_RATE = 30;
// The wire's frame-rate ceiling (a request carries 5..240).
const MAX_DISPLAY_RATE = 240;
const MIN_INTERVALS = 20;
const COMMON_RATES = [30, 48, 50, 60, 72, 75, 90, 100, 120, 144, 165, 240];
const SNAP_FRACTION = 0.06;

// The display's refresh rate in frames a second, from the milliseconds between successive
// requestAnimationFrame callbacks, or 0 when it cannot be told. A display refreshes at a fixed
// rate and a busy page only misses frames, so its intervals are the refresh interval or multiples
// of it, never shorter. The interval is therefore taken from the low end (the lower quartile): a
// page that missed most of its frames still shows the refresh interval, where a median would land
// on a doubled one and cap the stream for good. A rate close to a common one is taken as that
// one, since the interval is only measured.
export function displayRate(deltas) {
  const usable = deltas.filter(isSize).sort((a, b) => a - b);
  if (usable.length < MIN_INTERVALS) return 0;
  const measured = 1000 / usable[Math.floor(usable.length / 4)];
  const nearest = COMMON_RATES.reduce((best, rate) => (Math.abs(rate - measured) < Math.abs(best - measured) ? rate : best));
  const rate = Math.abs(nearest - measured) <= nearest * SNAP_FRACTION ? nearest : Math.round(measured);
  return rate < MIN_DISPLAY_RATE ? 0 : Math.min(MAX_DISPLAY_RATE, rate);
}

export function createQualityController({ defaults, preset, send, schedule = setTimeout, cancel = clearTimeout }) {
  let requested = copy(defaults);
  let effective = null;
  let offered = false;
  let connected = true;
  let timer = null;
  let isUserChangePending = false;
  let pendingSerial = null;
  let nextSerial = 0;
  let filter = "auto";
  let fitted = SCALE_FULL_PERMILLE;
  let refresh = 0;
  let autoFpsCap = 0;

  function canSend() {
    return connected && offered;
  }

  // The person's frame limit, held to the display's rate and any transport cap in Automatic
  // where known (0 means no limit).
  function frameLimit() {
    const display = refresh > 0 && autoFpsCap > 0 ? Math.min(refresh, autoFpsCap) : (refresh || autoFpsCap);
    if (display === 0) return requested.max_fps;
    return requested.max_fps === 0 ? display : Math.min(requested.max_fps, display);
  }

  // What a request carries. Manual is the person's own choice. Automatic asks for no more pixels
  // than the picture is shown in and no more frames than the display shows. `requested` itself
  // never holds either, so the panel keeps showing the person's choice.
  function toSend() {
    if (requested.manual) return copy(requested);
    return { ...requested, scale_permille: Math.min(requested.scale_permille, fitted), max_fps: frameLimit() };
  }

  function sendNow() {
    timer = null;
    isUserChangePending = false;
    if (!canSend()) return false;
    nextSerial = (nextSerial + 1) & 0xffff;
    pendingSerial = nextSerial;
    send(nextSerial, toSend());
    return true;
  }

  function queue(isUserChange = false) {
    if (!canSend()) return false;
    if (isUserChange) isUserChangePending = true;
    if (timer !== null) cancel(timer);
    timer = schedule(sendNow, DEBOUNCE_MS);
    return true;
  }

  function clearPending() {
    if (timer !== null) cancel(timer);
    timer = null;
    isUserChangePending = false;
    pendingSerial = null;
  }

  return {
    capability(value) {
      const wasOffered = offered;
      offered = Boolean(value);
      if (!offered) {
        clearPending();
      } else if (!wasOffered) {
        // The host reports the source size only once it has applied a request, so the fit cannot
        // be sent before this one: it goes at once, not after the delay a person's changes wait.
        sendNow();
      }
    },
    reconnect() {
      connected = true;
      offered = false;
      effective = null;
      clearPending();
    },
    disconnect() {
      connected = false;
      clearPending();
    },
    available: canSend,
    requested: () => copy(requested),
    // The scale the picture needs at the size it is shown in (fitScale). It is kept across
    // reconnects, since the window did not change. A change that alters what Automatic would send
    // is queued, so a window drag sends once it settles; `immediate` sends it now, for the first
    // fit of a session, so the host stops encoding at the source size as soon as it is known.
    fit(permille, immediate = false) {
      const before = toSend().scale_permille;
      fitted = permille;
      if (toSend().scale_permille === before) return false;
      if (!immediate) return queue();
      if (!canSend()) return false;
      if (timer !== null) cancel(timer);
      return sendNow();
    },
    // The display's refresh rate in frames a second (displayRate), 0 when unknown. Kept across
    // reconnects, since the display did not change. A change that alters what Automatic would send
    // is queued like the fit, so a rate measured again after a resize sends once it settles.
    rate(framesPerSecond) {
      const before = toSend().max_fps;
      refresh = isSize(framesPerSecond) ? framesPerSecond : 0;
      return toSend().max_fps !== before && queue();
    },
    // Bounds Automatic's display-rate target (e.g. 60 fps on proxied TCP so 120 Hz displays do not
    // halve the host sizer's encode budget); 0 lifts the cap. Manual mode is untouched.
    capAutoFps(limit) {
      const before = toSend().max_fps;
      autoFpsCap = isSize(limit) ? limit : 0;
      return toSend().max_fps !== before && queue();
    },
    effective: () => effective && copy(effective),
    pending: () => pendingSerial !== null || timer !== null,
    filter: () => filter,
    setFilter(value) {
      if (!["auto", "bilinear", "sharp"].includes(value)) return false;
      filter = value;
      return true;
    },
    change(changes) {
      requested = { ...requested, ...changes };
      return queue(true);
    },
    applyPreset(value) {
      requested = copy(preset(value));
      return queue(true);
    },
    flush: sendNow,
    receive(state) {
      if (isUserChangePending || (pendingSerial !== null && pendingSerial !== state.serial)) return;
      effective = copy(state);
      if (pendingSerial === state.serial) pendingSerial = null;
    },
  };
}
