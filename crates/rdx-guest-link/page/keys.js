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
const NAMED_KEYS = Object.freeze({
  Backspace: "Backspace",
  Enter: "Enter",
  Tab: "Tab",
  Escape: "Escape",
  Delete: "Delete",
  ArrowLeft: "ArrowLeft",
  ArrowRight: "ArrowRight",
  ArrowUp: "ArrowUp",
  ArrowDown: "ArrowDown",
});

const CHAR_TO_KEY = (() => {
  const map = Object.create(null);
  for (let i = 0; i < 26; i += 1) {
    const lower = String.fromCharCode(97 + i);
    const upper = String.fromCharCode(65 + i);
    const code = `Key${upper}`;
    map[lower] = { code, shift: false };
    map[upper] = { code, shift: true };
  }
  const shiftedDigits = [")", "!", "@", "#", "$", "%", "^", "&", "*", "("];
  for (let d = 0; d <= 9; d += 1) {
    const code = `Digit${d}`;
    map[String(d)] = { code, shift: false };
    map[shiftedDigits[d]] = { code, shift: true };
  }
  const punctuation = [
    [" ", "Space", false],
    ["\n", "Enter", false],
    ["\r", "Enter", false],
    ["\t", "Tab", false],
    ["-", "Minus", false],
    ["_", "Minus", true],
    ["=", "Equal", false],
    ["+", "Equal", true],
    ["[", "BracketLeft", false],
    ["{", "BracketLeft", true],
    ["]", "BracketRight", false],
    ["}", "BracketRight", true],
    ["\\", "Backslash", false],
    ["|", "Backslash", true],
    [";", "Semicolon", false],
    [":", "Semicolon", true],
    ["'", "Quote", false],
    ['"', "Quote", true],
    ["`", "Backquote", false],
    ["~", "Backquote", true],
    [",", "Comma", false],
    ["<", "Comma", true],
    [".", "Period", false],
    [">", "Period", true],
    ["/", "Slash", false],
    ["?", "Slash", true],
  ];
  for (const [ch, code, shift] of punctuation) {
    map[ch] = { code, shift };
  }
  return map;
})();

export function isMicToggleChord(event) {
  if (!event || event.code !== "KeyM") return false;
  const ctrlAltShift = Boolean(event.ctrlKey && event.altKey && event.shiftKey && !event.metaKey);
  const ctrlOptCmd = Boolean(event.ctrlKey && event.altKey && event.metaKey && !event.shiftKey);
  return ctrlAltShift || ctrlOptCmd;
}

export function createKeys({ canvas, current, isOver, isShowing, onInput = () => {}, beforeKey = () => {}, onMicToggleChord = null, onText = null }) {
  let isLocked = false;
  const swallowed = new Set();
  canvas.tabIndex = -1;

  function isOn(session) {
    return Boolean(session?.tab) && session === current() && !isOver(session) && session.isGranted && session.offersKeys === true && isShowing();
  }

  function isTyping(session) {
    return isOn(session) && document.activeElement === canvas;
  }

  function sync() {
    const wants = Boolean(document.fullscreenElement) && isTyping(current());
    if (wants === isLocked) return;
    isLocked = wants;
    const keyboard = navigator.keyboard;
    if (wants) keyboard?.lock?.()?.catch(() => {});
    else keyboard?.unlock?.();
  }

  function letGo(session) {
    swallowed.clear();
    if (!session?.tab || session.offersKeys !== true) return;
    if (session.lane && !session.retired && typeof session.tab.datagramReleaseKey === "function") {
      while (session.lane.sendReleaseKey()) {
      }
      return;
    }
    for (let bytes = session.tab.releaseKey(); bytes; bytes = session.tab.releaseKey()) {
      if (session.socket?.readyState === WebSocket.OPEN) session.socket.send(bytes);
    }
  }

  function letGoOrdinary(session) {
    swallowed.clear();
    if (session.lane && !session.retired && typeof session.tab.datagramReleaseOrdinaryKey === "function") {
      while (session.lane.sendReleaseOrdinaryKey()) {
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
      if (event.isComposing || event.keyCode === 229 || event.key === "Process") return;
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
      beforeKey();
      if (!isDown && (event.code === "MetaLeft" || event.code === "MetaRight" || event.code === "OSLeft" || event.code === "OSRight")) {
        letGoOrdinary(session);
      }
      if (!sendOneKey(session, event.code, isDown, event.repeat === true)) return;
      onInput();
      event.preventDefault();
      event.stopPropagation();
    };
  }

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

  function sendText(text) {
    const session = current();
    if (!isOn(session) || typeof text !== "string" || text.length === 0) return false;
    if (typeof session.tab.text === "function") {
      beforeKey();
      const bytes = session.tab.text(text);
      if (bytes && session.socket?.readyState === WebSocket.OPEN) {
        session.socket.send(bytes);
        onInput();
        return true;
      }
    }
    let sentAny = false;
    let flushed = false;
    let unmapped = "";
    for (const ch of text) {
      const mapping = CHAR_TO_KEY[ch];
      if (!mapping) {
        unmapped += ch;
        continue;
      }
      if (!flushed) {
        beforeKey();
        flushed = true;
      }
      if (mapping.shift) {
        const shiftDown = sendOneKey(session, "ShiftLeft", true, false);
        const keyDown = sendOneKey(session, mapping.code, true, false);
        if (keyDown) sendOneKey(session, mapping.code, false, false);
        if (shiftDown) sendOneKey(session, "ShiftLeft", false, false);
        if (keyDown) sentAny = true;
      } else {
        const keyDown = sendOneKey(session, mapping.code, true, false);
        if (keyDown) {
          sendOneKey(session, mapping.code, false, false);
          sentAny = true;
        }
      }
    }
    if (sentAny) onInput();
    if (unmapped.length > 0 && typeof onText === "function") {
      onText(unmapped);
    }
    return sentAny;
  }

  function attachMobileInput(input) {
    if (!input || typeof input.addEventListener !== "function") return;
    let isMobileComposing = false;
    input.addEventListener("compositionstart", () => {
      isMobileComposing = true;
      letGo(current());
    });
    input.addEventListener("compositionend", (event) => {
      isMobileComposing = false;
      const committed = typeof event?.data === "string" && event.data.length > 0 ? event.data : (input.value ?? "");
      input.value = "";
      if (committed) sendText(committed);
    });
    input.addEventListener("input", (event) => {
      if (isMobileComposing || event?.isComposing) return;
      if (event?.inputType === "deleteContentBackward") {
        input.value = "";
        sendChord(["Backspace"]);
        return;
      }
      if (event?.inputType === "insertLineBreak") {
        input.value = "";
        sendChord(["Enter"]);
        return;
      }
      const text = typeof event?.data === "string" && event.data.length > 0 ? event.data : (input.value ?? "");
      input.value = "";
      if (text) sendText(text);
    });
    input.addEventListener("keydown", (event) => {
      if (event.isComposing || isMobileComposing || event.keyCode === 229 || event.key === "Process") return;
      const code = NAMED_KEYS[event.key];
      if (!code) return;
      if (sendChord([code])) {
        event.preventDefault();
        event.stopPropagation();
      }
    });
    input.addEventListener("blur", () => {
      isMobileComposing = false;
      input.value = "";
      letGo(current());
    });
  }

  canvas.addEventListener("keydown", onKey(true));
  canvas.addEventListener("keyup", onKey(false));
  canvas.addEventListener("compositionstart", () => letGo(current()));
  canvas.addEventListener("compositionend", (event) => {
    const session = current();
    if (!isTyping(session)) return;
    const committed = typeof event?.data === "string" ? event.data : "";
    if (committed.length > 0) sendText(committed);
  });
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
  document.addEventListener("fullscreenchange", () => {
    if (!document.fullscreenElement) letGo(current());
    sync();
  });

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

  return { letGo, sync, focusIfIdle, sendChord, sendText, attachMobileInput };
}
