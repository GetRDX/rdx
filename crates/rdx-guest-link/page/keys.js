// The keyboard: click into the picture, then type. The picture takes focus from a click (never
// from the Tab order), and while it has focus every key goes to the host, which applies it as a
// key of its own desktop. The page package's tab says which keys the wire has and holds the ones
// that are down (`tab.key`, `tab.releaseKey`); this file decides when a key may go and when every
// held one is let go.
//
// Keys go only while all of these hold: the session is the page's own and not over, it was granted
// input, its host offered keys (a host that did not, rc.7 and every release before it, ends the
// session over a key message), the picture is showing, and the picture has focus.
//
// Escape and Tab: while the picture has focus they go to the host, as a remote desktop needs them,
// and the toolbar's own Escape (close a popover) and Tab (mark keyboard use) do not see them. The
// toolbar keeps both whenever focus is in the toolbar, which a click on it gives it.
//
// A held key is let go when the picture loses focus, the window does, the page is hidden, full
// screen is left, and
// when the session ends, drops, is replaced or the page is left (`letGo` runs from the page's
// `retire`, which each of those goes through). A session whose tab is gone sends nothing: its
// host lets go of what it holds by itself.
//
// In full screen, with keys on, the browser's reserved shortcuts (Ctrl+W, Alt+F4, the Windows key)
// are asked for with Keyboard Lock where the browser has it (Chromium), so that they reach the
// host. It is held only while the picture has focus, so the toolbar and the browser keep their
// own keys when the person is not typing into the picture.
// Whether a keyboard event is the local microphone toggle chord (ShortcutKeys + M:
// Ctrl+Alt+Shift+M on all platforms, or Ctrl+Option+Cmd+M on macOS). Consumed locally and
// never forwarded to the remote computer.
export function isMicToggleChord(event) {
  if (!event || event.code !== "KeyM") return false;
  const ctrlAltShift = Boolean(event.ctrlKey && event.altKey && event.shiftKey && !event.metaKey);
  const ctrlOptCmd = Boolean(event.ctrlKey && event.altKey && event.metaKey && !event.shiftKey);
  return ctrlAltShift || ctrlOptCmd;
}

export function createKeys({ canvas, current, isOver, isShowing, onInput = () => {}, beforeKey = () => {}, onMicToggleChord = null }) {
  let isLocked = false;
  const swallowed = new Set();
  canvas.tabIndex = -1;

  // Whether the session's keys are on, apart from where focus is.
  function isOn(session) {
    return Boolean(session?.tab) && session === current() && !isOver(session) && session.isGranted && session.offersKeys === true && isShowing();
  }

  function isTyping(session) {
    return isOn(session) && document.activeElement === canvas;
  }

  // Keyboard Lock follows full screen and typing; a rejected or missing one changes nothing.
  function sync() {
    const wants = Boolean(document.fullscreenElement) && isTyping(current());
    if (wants === isLocked) return;
    isLocked = wants;
    const keyboard = navigator.keyboard;
    if (wants) keyboard?.lock?.()?.catch(() => {});
    else keyboard?.unlock?.();
  }

  // Lets go of every key the session's tab holds, each sent if the socket is open.
  function letGo(session) {
    swallowed.clear();
    if (!session?.tab || session.offersKeys !== true) return;
    if (session.lane && !session.retired && typeof session.tab.datagramReleaseKey === "function") {
      while (session.lane.sendReleaseKey()) {
        // Drains held keys over datagrams (or stream fallback) in sealing order.
      }
      return;
    }
    for (let bytes = session.tab.releaseKey(); bytes; bytes = session.tab.releaseKey()) {
      if (session.socket?.readyState === WebSocket.OPEN) session.socket.send(bytes);
    }
  }

  // Browsers on a Mac deliver no keyup for a key pressed while Command is held (Cmd+C sends
  // Command down, C down, Command up), which would leave C down on the host. So the keys that are
  // not modifiers are let go just before Command's up, and the host sees C up before Command up.
  // Where the browser does deliver C's up, it finds C not held and sends nothing.
  function letGoOrdinary(session) {
    swallowed.clear();
    if (session.lane && !session.retired && typeof session.tab.datagramReleaseOrdinaryKey === "function") {
      while (session.lane.sendReleaseOrdinaryKey()) {
        // Drains non-modifier keys in order before Command's up.
      }
      return;
    }
    for (let bytes = session.tab.releaseOrdinaryKey(); bytes; bytes = session.tab.releaseOrdinaryKey()) {
      if (session.socket.readyState === WebSocket.OPEN) session.socket.send(bytes);
    }
  }

  function sendOneKey(session, code, isDown, isRepeat) {
    if (session.lane && typeof session.tab.datagramKey === "function") {
      return session.lane.sendKey(code, isDown, isRepeat);
    }
    const bytes = session.tab.key(code, isDown, isRepeat);
    if (!bytes) return false;
    if (session.socket.readyState === WebSocket.OPEN) session.socket.send(bytes);
    return true;
  }

  function onKey(isDown) {
    return (event) => {
      const session = current();
      if (!isTyping(session)) return;
      // Leave active IME composition events alone so the browser can finish composing text cleanly.
      if (event.isComposing || event.keyCode === 229 || event.key === "Process") return;
      // Local ShortcutKeys + M microphone toggle: swallowed on down, repeat, and up so no stray
      // KeyM transition ever reaches the host.
      if (isDown) {
        if (
          typeof onMicToggleChord === "function" &&
          isMicToggleChord(event) &&
          session.tab?.hostOffersMic?.()
        ) {
          if (event.repeat !== true) onMicToggleChord();
          swallowed.add(event.code);
          event.preventDefault();
          event.stopPropagation();
          return;
        }
        if (event.repeat === true && swallowed.has(event.code)) {
          event.preventDefault();
          event.stopPropagation();
          return;
        }
        swallowed.delete(event.code);
      } else if (swallowed.has(event.code)) {
        swallowed.delete(event.code);
        event.preventDefault();
        event.stopPropagation();
        return;
      }
      // Flush coalesced pointer/wheel deltas before sending any key transition so modifier chords
      // (Ctrl+scroll, Shift+drag) and hotkeys can never be reordered ahead of buffered pointer input.
      beforeKey();
      // Sealed messages must leave in the order they were sealed (the host opens them by nonce),
      // so the ordinary keys' ups are sealed and sent before Command's up is sealed.
      if (!isDown && (event.code === "MetaLeft" || event.code === "MetaRight" || event.code === "OSLeft" || event.code === "OSRight")) {
        letGoOrdinary(session);
      }
      if (!sendOneKey(session, event.code, isDown, event.repeat === true)) return;
      onInput();
      event.preventDefault();
      event.stopPropagation();
    };
  }

  /// Sends a synthesized key chord (e.g. ["ControlLeft", "Space"]) in down-then-reverse-up order.
  function sendChord(codes) {
    const session = current();
    if (!isOn(session) || !Array.isArray(codes) || codes.length === 0) return false;
    beforeKey();
    const pressed = [];
    for (const code of codes) {
      if (sendOneKey(session, code, true, false)) pressed.push(code);
    }
    for (let i = pressed.length - 1; i >= 0; i -= 1) {
      sendOneKey(session, pressed[i], false, false);
    }
    if (pressed.length > 0) onInput();
    return pressed.length > 0;
  }

  canvas.addEventListener("keydown", onKey(true));
  canvas.addEventListener("keyup", onKey(false));
  canvas.addEventListener("compositionstart", () => letGo(current()));
  canvas.addEventListener("pointerdown", (event) => {
    if (!event.isPrimary || !current()?.isGranted) return;
    canvas.focus({ preventScroll: true });
    sync();
  });
  canvas.addEventListener("blur", () => {
    letGo(current());
    sync();
  });
  window.addEventListener("blur", () => letGo(current()));
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState !== "visible") letGo(current());
  });
  // Keyboard Lock makes the person hold Escape to leave full screen, and the browser may not
  // deliver that Escape's keyup to the page, so leaving lets go of what is held.
  document.addEventListener("fullscreenchange", () => {
    if (!document.fullscreenElement) letGo(current());
    sync();
  });

  // Auto-focus the picture when nothing else visible (a dialog or toolbar button) holds focus,
  // so typing works as soon as the picture shows or a password prompt closes.
  function focusIfIdle() {
    const session = current();
    if (!session?.isGranted) return;
    const active = document.activeElement;
    if (
      active !== null
      && active !== document.body
      && document.body?.contains(active)
      && !active.closest?.("[hidden]")
    ) {
      return;
    }
    canvas.focus({ preventScroll: true });
    sync();
  }

  return { letGo, sync, focusIfIdle, sendChord };
}
