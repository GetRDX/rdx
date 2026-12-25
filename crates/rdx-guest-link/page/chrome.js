// What the page draws besides the picture: the toolbar pill with its anchor, the statistics
// popover, the line that says whether the viewer controls the pointer, and the centred card.
// Icons are drawn as SVG elements: the page's policy admits no inline style and no images.
//
// The pill follows `toolbar.js`. This file feeds it the pointer and time, and keeps its one
// timer, which runs only while the machine says time can change something.
import { createToolbar } from "./toolbar.js";
import { isMicToggleChord } from "./keys.js";

const SVG_NS = "http://www.w3.org/2000/svg";
const STATS_REFRESH_MS = 1000;
const VIEW_ONLY = "View only";
const CONTROLLING = "You control the pointer";
const NO_FIGURE = "—";
const SOUND_LABEL = "Turn on sound";
const COPY_DIAGNOSTICS_LABEL = "Copy diagnostics";
const COPY_DIAGNOSTICS_COPIED = "Copied";
const COPY_DIAGNOSTICS_FAILED = "Copy failed";
const COPY_FEEDBACK_MS = 2000;

const ICONS = {
  statistics: ["M2.5 11.5A5.5 5.5 0 0 1 13.5 11.5", "M8 11.5L10.6 7.2"],
  enterFullscreen: ["M2.5 6V2.5H6", "M10 2.5H13.5V6", "M13.5 10V13.5H10", "M6 13.5H2.5V10"],
  exitFullscreen: ["M6 2.5V6H2.5", "M10 2.5V6H13.5", "M13.5 10H10V13.5", "M2.5 10H6V13.5"],
  disconnect: ["M3.5 3.5L12.5 12.5", "M12.5 3.5L3.5 12.5"],
  chevron: ["M4 6L8 10L12 6"],
  sound: ["M2.5 6.5H5L8.5 3.5V12.5L5 9.5H2.5Z", "M10.5 5.5C11.8 6.8 11.8 9.2 10.5 10.5"],
  soundMuted: ["M2.5 6.5H5L8.5 3.5V12.5L5 9.5H2.5Z", "M10.5 6L14 9.5", "M14 6L10.5 9.5"],
  mic: [
    "M8 2.5A2 2 0 0 0 6 4.5V8A2 2 0 0 0 10 8V4.5A2 2 0 0 0 8 2.5Z",
    "M4.5 7.5A3.5 3.5 0 0 0 11.5 7.5",
    "M8 11V13.5",
    "M6 13.5H10",
  ],
  micOff: [
    "M6 4.5A2 2 0 0 1 10 4.5V7.2",
    "M4.5 7.5A3.5 3.5 0 0 0 9.6 10.6",
    "M8 11V13.5",
    "M6 13.5H10",
    "M3 3L13 13",
  ],
  micMenu: ["M5 6.5L8 9.5L11 6.5"],
  pointerLock: ["M8 2.5V5", "M8 11V13.5", "M2.5 8H5", "M11 8H13.5", "M6.5 8A1.5 1.5 0 1 0 9.5 8A1.5 1.5 0 1 0 6.5 8"],
};

function icon(name) {
  const svg = document.createElementNS(SVG_NS, "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("aria-hidden", "true");
  for (const d of ICONS[name]) {
    const path = document.createElementNS(SVG_NS, "path");
    path.setAttribute("d", d);
    svg.append(path);
  }
  return svg;
}

function make(tag, className) {
  const node = document.createElement(tag);
  for (const name of className ? className.split(" ") : []) {
    node.classList.add(name);
  }
  return node;
}

function button(className, label, iconName) {
  const node = make("button", className);
  node.setAttribute("type", "button");
  node.setAttribute("aria-label", label);
  node.setAttribute("title", label);
  node.append(icon(iconName));
  return node;
}

function figure(value, digits, unit = "") {
  return value === null ? NO_FIGURE : `${value.toFixed(digits)}${unit}`;
}

/// `onDisconnect()` runs when the person presses Disconnect; `getStats(now)` gives the figures
/// of the session now, or null before there is one; `onCopyDiagnostics()` returns the
/// privacy-safe diagnostics text snapshot to copy.
export function createChrome({ onDisconnect, getStats, onPointerLock, onSoundToggle, onCopyDiagnostics = null }) {
  let quality = null;
  let qualityWords = null;
  let supportsSharp = false;
  let micTools = null;
  let micState = null;
  let micHasInputKeys = false;
  const root = make("div", "chrome");
  const anchor = button("anchor", "Show toolbar", "chevron");
  const micAnchorDot = make("span", "mic-anchor-dot");
  micAnchorDot.setAttribute("role", "status");
  micAnchorDot.setAttribute("aria-label", "Mic live");
  micAnchorDot.hidden = true;
  const dock = make("div", "dock");
  const pill = make("div", "pill");
  pill.setAttribute("role", "toolbar");
  pill.setAttribute("aria-label", "Session controls");
  const hint = make("p", "hint");
  const popover = make("div", "stats");
  const card = make("div", "card");
  card.setAttribute("role", "dialog");
  // What Escape runs on the current card: its `isCancel` action, if it has one.
  let cancelAction = null;
  // Each card shown has its own number, so that a card shown over another is not hidden for the one it
  // replaced.
  let cardShown = 0;
  card.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && cancelAction !== null) {
      event.preventDefault();
      cancelAction.run();
    }
  });
  const qualityPanel = make("section", "quality-panel");
  const micPanel = make("section", "mic-panel");

  const statistics = button("", "Statistics", "statistics");
  statistics.setAttribute("aria-expanded", "false");
  const qualityButton = button("", "", "statistics");
  qualityButton.hidden = true;
  const soundToggle = button("", "Mute sound", "sound");
  soundToggle.setAttribute("aria-pressed", "false");
  soundToggle.hidden = true;
  let isSoundMuted = false;
  const micToggle = button("mic-toggle", "Microphone", "micOff");
  micToggle.setAttribute("aria-pressed", "false");
  micToggle.hidden = true;
  const micMenuButton = button("mic-menu", "Microphone", "micMenu");
  micMenuButton.setAttribute("aria-haspopup", "true");
  micMenuButton.setAttribute("aria-expanded", "false");
  micMenuButton.hidden = true;
  const pointerLockButton = button("", "Pointer lock, off", "pointerLock");
  pointerLockButton.setAttribute("aria-pressed", "false");
  pointerLockButton.hidden = true;
  let isPointerLockOn = false;
  const disconnect = button("disconnect", "Disconnect", "disconnect");
  pill.append(qualityButton, soundToggle, micToggle, micMenuButton, pointerLockButton, statistics);
  let fullscreen = null;
  if (document.fullscreenEnabled) {
    fullscreen = button("", "Fullscreen, off", "enterFullscreen");
    pill.append(fullscreen);
  }
  pill.append(disconnect);
  dock.append(pill, hint, popover);
  const qualityTitle = make("h2");
  const qualityNotice = make("p", "quality-notice");
  const qualityRows = make("div", "quality-rows");
  qualityPanel.append(qualityTitle, qualityNotice, qualityRows);
  const micHeader = make("div", "mic-panel-header");
  const micTitle = make("h2");
  const micBadge = make("span", "mic-badge");
  micHeader.append(micTitle, micBadge);
  const micPowerButton = make("button", "mic-power");
  micPowerButton.setAttribute("type", "button");
  micPowerButton.setAttribute("aria-pressed", "false");
  const micPttButton = make("button", "mic-ptt");
  micPttButton.setAttribute("type", "button");
  const micMeter = make("progress", "mic-meter");
  micMeter.setAttribute("max", "100");
  micMeter.setAttribute("value", "0");
  micMeter.value = 0;
  const micModeLabel = make("span");
  const micModeSelect = document.createElement("select");
  micModeSelect.classList.add("mic-mode");
  const micModeRow = make("label", "mic-row");
  micModeRow.append(micModeLabel, micModeSelect);
  const micDeviceLabel = make("span");
  const micDeviceSelect = document.createElement("select");
  micDeviceSelect.classList.add("mic-device");
  const micDeviceRow = make("label", "mic-row");
  micDeviceRow.append(micDeviceLabel, micDeviceSelect);
  const micNoiseLabel = make("span");
  const micNoiseToggle = make("button", "mic-noise-suppression");
  micNoiseToggle.setAttribute("type", "button");
  micNoiseToggle.setAttribute("role", "switch");
  micNoiseToggle.setAttribute("aria-checked", "true");
  const micNoiseRow = make("div", "mic-row mic-toggle-row");
  micNoiseRow.append(micNoiseLabel, micNoiseToggle);
  const micNoiseNote = make("p", "mic-noise-note");
  const micVoiceTrigger = make("button", "mic-voice-trigger");
  micVoiceTrigger.setAttribute("type", "button");
  micVoiceTrigger.textContent = "⌃Space";
  micVoiceTrigger.hidden = true;
  const micNote = make("p", "mic-note");
  micNote.setAttribute("role", "status");
  micNote.hidden = true;
  const micActions = make("div", "mic-actions");
  micActions.append(micPowerButton, micPttButton, micMeter, micVoiceTrigger);
  const micRows = make("div", "mic-rows");
  micRows.append(micActions, micModeRow, micDeviceRow, micNoiseRow, micNoiseNote, micNote);
  micPanel.append(micHeader, micRows);
  document.body.append(qualityPanel, micPanel);
  // A browser plays no sound before the person asks, so sound the host offers waits behind this,
  // in plain sight rather than in the pill that hides.
  const sound = make("button", "sound");
  const soundLabel = make("span");
  soundLabel.textContent = SOUND_LABEL;
  sound.setAttribute("type", "button");
  sound.setAttribute("aria-label", SOUND_LABEL);
  sound.append(icon("sound"), soundLabel);
  sound.hidden = true;
  let onSound = null;
  // The offer of the route without the proxy in mid-session: a control in plain sight that the person
  // presses, never a card that opens by itself and would take the keys typed into the picture. It belongs to
  // the page load, so a new stream connection keeps it.
  const routeOffer = make("button", "route-offer");
  routeOffer.setAttribute("type", "button");
  routeOffer.setAttribute("aria-haspopup", "dialog");
  routeOffer.hidden = true;
  let onRoute = null;
  // While a session is on the direct route: a line that says so, and the control that leaves it for the
  // protected route, pressed once.
  const routeOn = make("p", "route-on");
  routeOn.setAttribute("role", "status");
  routeOn.hidden = true;
  const routeSwitch = make("button", "route-switch");
  routeSwitch.setAttribute("type", "button");
  routeSwitch.hidden = true;
  let onSwitch = null;
  // Bilateral WebRTC P2P route indicator ("Direct (P2P)" vs "P2P: …") and toggle/revoke control,
  // shown only when the host advertises WebRTC P2P support.
  const p2pBadge = make("p", "p2p-badge");
  p2pBadge.setAttribute("role", "status");
  p2pBadge.hidden = true;
  const p2pAction = make("button", "p2p-action");
  p2pAction.setAttribute("type", "button");
  p2pAction.hidden = true;
  let onP2pAction = null;
  // A line the page says once, politely, and takes away a while later (`notify`). The region stays in place and
  // only its line comes and goes, so a screen reader hears each new line.
  const notice = make("div", "notice");
  notice.setAttribute("role", "status");
  let noticeTimer = null;
  // Sound and the route stack in the top-right corner, any or all of them, with the page's line under them.
  const corner = make("div", "corner");
  corner.append(sound, routeOffer, routeOn, routeSwitch, p2pBadge, p2pAction, notice);
  root.append(anchor, micAnchorDot, dock, corner);
  document.body.append(root, card);

  const values = {};
  let lossRow = null;
  for (const [key, label] of [
    ["fps", "Frames per second"],
    ["mbps", "Mbit/s received"],
    ["decode", "Decode time"],
    ["size", "Picture size"],
    ["codec", "Codec"],
    ["path", "Path"],
    ["rtt", "Round trip"],
    ["hostTarget", "Host target"],
    ["loss", "Loss / FEC"],
  ]) {
    const row = make("div", "row");
    const name = make("span");
    name.textContent = label;
    values[key] = make("span", "value");
    row.append(name, values[key]);
    if (key === "loss") {
      lossRow = row;
      row.hidden = true;
    }
    popover.append(row);
  }
  let copyButton = null;
  let copyTimer = null;
  if (typeof onCopyDiagnostics === "function") {
    const actions = make("div", "stats-actions");
    copyButton = make("button", "stats-copy");
    copyButton.setAttribute("type", "button");
    copyButton.textContent = COPY_DIAGNOSTICS_LABEL;
    actions.append(copyButton);
    popover.append(actions);
  }

  let bar;
  let timer = null;
  let scheduledDue = null;
  let cachedPillBounds = null;
  let wasInRevealZone = false;
  let wasButtonHeld = false;
  let refresh = null;
  let isPresenting = false;
  let isPopoverOpen = false;
  let isFocusInside = false;
  let isUsingKeyboard = false;
  let qualityOpen = false;
  let micOpen = false;
  let isPttHeld = false;

  function controlRow(label, input, value = null) {
    const row = make(input.tagName === "DIV" ? "div" : "label", "quality-row");
    const name = make("span");
    name.textContent = label;
    const control = make("span", "quality-control");
    control.append(input);
    if (value) control.append(value);
    row.append(name, control);
    qualityRows.append(row);
    return input;
  }

  function option(select, value, text) {
    const item = document.createElement("option");
    item.value = String(value);
    item.textContent = text;
    select.append(item);
  }

  function changeQuality(changes) {
    if (quality.change(changes)) qualityNotice.textContent = qualityWords.applying;
  }

  function renderQuality() {
    if (!quality) return;
    const available = quality.available();
    const settings = quality.requested();
    const current = quality.effective();
    qualityTitle.textContent = qualityWords.quality;
    qualityNotice.textContent = available
      ? (quality.pending() ? qualityWords.applying : "")
      : qualityWords.hostUnsupported;
    qualityRows.replaceChildren();
    const mode = document.createElement("select");
    option(mode, false, qualityWords.auto);
    option(mode, true, qualityWords.manual);
    mode.value = String(settings.manual);
    mode.disabled = !available;
    controlRow(qualityWords.mode, mode).addEventListener("change", () => changeQuality({ manual: mode.value === "true" }));

    const presets = make("div", "quality-presets");
    const nativeSize = current ? ` ${current.native_width}×${current.native_height}` : "";
    for (const [value, text] of [["Native", qualityWords.native + nativeSize], ["SharpText", qualityWords.sharpText], ["SmoothMotion", qualityWords.smoothMotion], ["LowBandwidth", qualityWords.lowBandwidth]]) {
      const item = make("button", "quality-preset");
      item.type = "button";
      item.textContent = text;
      item.disabled = !available;
      item.addEventListener("click", () => {
        quality.applyPreset(value);
        renderQuality();
      });
      presets.append(item);
    }
    controlRow(qualityWords.presets, presets);

    const priority = document.createElement("input");
    const priorityValue = make("output", "quality-value");
    priority.type = "range"; priority.min = "0"; priority.max = "4"; priority.step = "1"; priority.value = settings.priority; priority.disabled = !available;
    const priorities = [qualityWords.performance, qualityWords.leaningPerformance, qualityWords.balanced, qualityWords.leaningQuality, qualityWords.qualityPriority];
    priorityValue.textContent = priorities[settings.priority];
    controlRow(qualityWords.priority, priority, priorityValue).addEventListener("input", () => {
      priorityValue.textContent = priorities[Number(priority.value)];
      changeQuality({ priority: Number(priority.value) });
    });

    const scale = document.createElement("input");
    const scaleValue = make("output", "quality-value");
    scale.type = "range"; scale.min = "100"; scale.max = "1000"; scale.step = "50"; scale.value = settings.scale_permille; scale.disabled = !available;
    scaleValue.textContent = `${settings.scale_permille / 10} %`;
    controlRow(qualityWords.resolution, scale, scaleValue).addEventListener("input", () => {
      scaleValue.textContent = `${Number(scale.value) / 10} %`;
      changeQuality({ scale_permille: Number(scale.value) });
    });

    const fps = document.createElement("select");
    for (const value of [0, 15, 30, 60, 120]) option(fps, value, value === 0 ? qualityWords.noLimit : `${value} fps`);
    fps.value = String(settings.max_fps); fps.disabled = !available;
    controlRow(qualityWords.frameRate, fps).addEventListener("change", () => changeQuality({ max_fps: Number(fps.value) }));
    const bitrate = document.createElement("select");
    for (const value of [0, 1000, 2000, 4000, 8000, 16000]) option(bitrate, value, value === 0 ? qualityWords.noLimit : `${value / 1000} Mbps`);
    bitrate.value = String(settings.max_bitrate_kbps); bitrate.disabled = !available || current?.bitrate_kbps === 0;
    controlRow(qualityWords.bitrate, bitrate).addEventListener("change", () => changeQuality({ max_bitrate_kbps: Number(bitrate.value) }));
    const audio = document.createElement("input"); audio.type = "checkbox"; audio.checked = settings.reduce_audio; audio.disabled = !available || current?.audio === 0;
    controlRow(qualityWords.reduceSound, audio).addEventListener("change", () => changeQuality({ reduce_audio: audio.checked }));
    const filter = document.createElement("select");
    option(filter, "auto", qualityWords.filterAuto);
    option(filter, "bilinear", qualityWords.filterBilinear);
    if (supportsSharp) option(filter, "sharp", qualityWords.filterSharp);
    filter.value = quality.filter();
    controlRow(qualityWords.filter, filter).addEventListener("change", () => quality.setFilter(filter.value));
    if (current) {
      const effective = make("p", "quality-effective");
      const audioText = [qualityWords.soundUnavailable, qualityWords.soundFull, qualityWords.soundReduced, qualityWords.soundPaused][current.audio];
      const target = current.bitrate_kbps === 0 ? qualityWords.unavailable : `${current.bitrate_kbps / 1000} Mbps`;
      effective.textContent = `${qualityWords.currentOutput} ${current.width}×${current.height} · ${qualityWords.enforcedFrameLimit} ${current.fps} fps · ${qualityWords.targetBitrate} ${target} · ${audioText}`;
      qualityRows.append(effective);
    }
  }

  const now = () => performance.now();

  function renderAnchor() {
    const anchorHidden = !isPresenting || bar.isShown();
    anchor.hidden = anchorHidden;
    micAnchorDot.hidden = anchorHidden || !bar.micActiveIndicator();
  }

  function renderMic() {
    const words = micTools?.words;
    const state = micState;
    const visible = Boolean(words && state?.offered);
    micToggle.hidden = !visible;
    micMenuButton.hidden = !visible;
    const isOn = Boolean(visible && state.isOn);
    const isBlocked = Boolean(visible && state.isBlocked);
    bar?.setMicActive?.(isOn);
    if (words) {
      micAnchorDot.setAttribute("aria-label", words.micLive);
      micAnchorDot.setAttribute("title", words.micLive);
      micPanel.setAttribute("aria-label", words.microphone);
      micMenuButton.setAttribute("aria-label", `${words.microphone} ${words.micMode}`);
      micMenuButton.setAttribute("title", words.microphone);
    }
    if (!visible) {
      if (micOpen) setMicOpen(false);
      renderAnchor();
      invalidatePillBounds();
      return;
    }
    const label = isOn ? words.micOn : words.micOff;
    micToggle.setAttribute("aria-label", label);
    micToggle.setAttribute("title", label);
    micToggle.setAttribute("aria-pressed", String(isOn));
    micToggle.classList.toggle("is-live", isOn);
    micToggle.classList.toggle("is-unavailable", isBlocked);
    micToggle.replaceChildren(icon(isOn ? "mic" : "micOff"));

    micTitle.textContent = words.microphone;
    micBadge.textContent = state.isLive ? words.micLive : (isOn ? words.micOn : words.micMuted);
    micBadge.classList.toggle("is-live", isOn);

    micPowerButton.textContent = isOn ? words.micOn : words.micOff;
    micPowerButton.setAttribute("aria-pressed", String(isOn));
    micPowerButton.classList.toggle("is-live", isOn);
    micPowerButton.disabled = isBlocked;

    micPttButton.textContent = words.holdToTalk;
    micPttButton.classList.toggle("is-live", isPttHeld && isOn);
    micPttButton.disabled = isBlocked;

    micMeter.setAttribute("aria-label", words.microphone);
    const meterPct = Math.round(Math.max(0, Math.min(1, state.level ?? 0)) * 100);
    micMeter.value = meterPct;
    micMeter.setAttribute("value", String(meterPct));

    micModeLabel.textContent = words.micMode;
    micModeSelect.replaceChildren();
    option(micModeSelect, "toggle", words.continuous);
    option(micModeSelect, "ptt", words.holdToTalk);
    micModeSelect.value = state.mode === "ptt" ? "ptt" : "toggle";
    micModeSelect.disabled = isBlocked;

    micDeviceLabel.textContent = words.inputDevice;
    micDeviceSelect.replaceChildren();
    option(micDeviceSelect, "", words.defaultInput);
    for (const dev of state.devices ?? []) {
      option(micDeviceSelect, dev.deviceId, dev.label);
    }
    micDeviceSelect.value = state.selectedDeviceId ?? "";
    micDeviceSelect.disabled = isBlocked;

    micNoiseLabel.textContent = words.noiseSuppression ?? "";
    const nsOn = state.noiseSuppression !== false;
    micNoiseToggle.setAttribute("aria-checked", String(nsOn));
    micNoiseToggle.setAttribute("aria-label", words.noiseSuppression ?? "");
    micNoiseToggle.classList.toggle("is-on", nsOn);
    micNoiseToggle.disabled = isBlocked;
    micNoiseNote.textContent = words.noiseSuppressionNote ?? "";
    micNoiseNote.hidden = !words.noiseSuppressionNote;

    const showVoiceTrigger = Boolean(micTools?.isMacHost && micHasInputKeys);
    micVoiceTrigger.hidden = !showVoiceTrigger;
    micVoiceTrigger.disabled = !showVoiceTrigger || !state.canSendVoiceTrigger;

    const noteText = typeof state.note === "string" && state.note.length > 0 ? state.note : "";
    micNote.textContent = noteText;
    micNote.hidden = noteText.length === 0;

    renderAnchor();
    invalidatePillBounds();
  }

  const REVEAL_ZONE_Y = 28;

  function invalidatePillBounds() {
    cachedPillBounds = null;
  }

  function pillBounds() {
    if (cachedPillBounds === null) {
      const { left, top, right, bottom } = pill.getBoundingClientRect();
      cachedPillBounds = { left, top, right, bottom };
    }
    return cachedPillBounds;
  }

  function keepClock() {
    const due = bar.nextDeadline();
    if (due === scheduledDue && (due === null) === (timer === null)) {
      return;
    }
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
    scheduledDue = due;
    if (due !== null) {
      timer = setTimeout(() => {
        timer = null;
        scheduledDue = null;
        step(() => bar.tick(now()));
      }, Math.max(0, due - now()));
    }
  }

  function step(change) {
    if (bar.isShown() || (!root.hidden && cachedPillBounds === null)) {
      bar.setBounds(pillBounds());
    }
    change();
    if (bar.isShown() && cachedPillBounds === null) {
      bar.setBounds(pillBounds());
    }
    keepClock();
  }

  function startMachine() {
    invalidatePillBounds();
    wasInRevealZone = false;
    wasButtonHeld = false;
    bar = createToolbar({
      onChange(isShown) {
        dock.classList.toggle("is-hidden", !isShown);
        if (isShown) invalidatePillBounds();
        renderAnchor();
      },
    });
    dock.classList.remove("is-hidden");
    renderAnchor();
    keepClock();
  }

  function holdOpen() {
    step(() => bar.interactionOpen(isPopoverOpen || micOpen || (isUsingKeyboard && isFocusInside), now()));
  }

  function resetCopyLabel() {
    clearTimeout(copyTimer);
    copyTimer = null;
    if (copyButton) copyButton.textContent = COPY_DIAGNOSTICS_LABEL;
  }

  function flashCopyLabel(text) {
    if (!copyButton || !isPopoverOpen) return;
    clearTimeout(copyTimer);
    copyButton.textContent = text;
    copyTimer = setTimeout(() => {
      copyTimer = null;
      if (copyButton) copyButton.textContent = COPY_DIAGNOSTICS_LABEL;
    }, COPY_FEEDBACK_MS);
  }

  function copyFallback(text) {
    if (typeof document.execCommand !== "function") return false;
    const area = make("textarea", "stats-copy-sink");
    area.setAttribute("readonly", "");
    area.setAttribute("aria-hidden", "true");
    area.tabIndex = -1;
    area.value = text;
    document.body.append(area);
    try {
      area.focus?.();
      area.select?.();
      return Boolean(document.execCommand("copy"));
    } catch (_error) {
      return false;
    } finally {
      area.remove?.();
    }
  }

  function copyDiagnostics() {
    if (typeof onCopyDiagnostics !== "function") return;
    let text;
    try {
      text = onCopyDiagnostics();
    } catch (_error) {
      flashCopyLabel(COPY_DIAGNOSTICS_FAILED);
      return;
    }
    if (typeof text !== "string" || text.length === 0) {
      flashCopyLabel(COPY_DIAGNOSTICS_FAILED);
      return;
    }
    const clipboard = globalThis.navigator?.clipboard;
    if (typeof clipboard?.writeText === "function") {
      try {
        Promise.resolve(clipboard.writeText(text)).then(
          () => flashCopyLabel(COPY_DIAGNOSTICS_COPIED),
          () => flashCopyLabel(copyFallback(text) ? COPY_DIAGNOSTICS_COPIED : COPY_DIAGNOSTICS_FAILED),
        );
        return;
      } catch (_error) {
        // Fall through to execCommand fallback.
      }
    }
    flashCopyLabel(copyFallback(text) ? COPY_DIAGNOSTICS_COPIED : COPY_DIAGNOSTICS_FAILED);
  }

  function showFigures() {
    const stats = getStats(now());
    values.fps.textContent = stats ? figure(stats.framesPerSecond, 0) : NO_FIGURE;
    values.mbps.textContent = stats ? figure(stats.megabitsPerSecond, 1) : NO_FIGURE;
    values.decode.textContent = stats ? figure(stats.decodeMs, 1, " ms") : NO_FIGURE;
    values.size.textContent = stats?.width != null ? `${stats.width}×${stats.height}` : NO_FIGURE;
    values.codec.textContent = stats?.codec ?? NO_FIGURE;
    values.path.textContent = stats?.pathLabel ?? NO_FIGURE;
    values.rtt.textContent = stats?.rttText ?? NO_FIGURE;
    values.hostTarget.textContent = stats?.hostTargetText ?? NO_FIGURE;
    const showLoss = Boolean(stats?.onDatagrams);
    if (lossRow) lossRow.hidden = !showLoss;
    values.loss.textContent = showLoss ? (stats?.lossText ?? NO_FIGURE) : NO_FIGURE;
  }

  function refreshFigures() {
    showFigures();
    refresh = setTimeout(refreshFigures, STATS_REFRESH_MS);
  }

  function setPopover(isOpen) {
    if (isOpen === isPopoverOpen) {
      return;
    }
    isPopoverOpen = isOpen;
    popover.hidden = !isOpen;
    statistics.setAttribute("aria-expanded", String(isOpen));
    clearTimeout(refresh);
    refresh = null;
    if (isOpen) {
      refreshFigures();
    } else {
      resetCopyLabel();
    }
    holdOpen();
  }

  function setQualityOpen(isOpen) {
    if (!quality) return;
    qualityOpen = isOpen;
    qualityPanel.hidden = !isOpen;
    qualityButton.setAttribute("aria-expanded", String(isOpen));
    if (isOpen) {
      setMicOpen(false);
      renderQuality();
    }
    holdOpen();
  }

  function setMicOpen(isOpen) {
    const next = Boolean(isOpen && micTools && micState?.offered);
    if (next === micOpen && micPanel.hidden === !next) return;
    micOpen = next;
    micPanel.hidden = !next;
    micMenuButton.setAttribute("aria-expanded", String(next));
    if (next) {
      setQualityOpen(false);
      setPopover(false);
      micTools?.onOpen?.();
      renderMic();
    }
    holdOpen();
  }

  function renderFullscreen() {
    const isOn = Boolean(document.fullscreenElement);
    fullscreen.setAttribute("aria-label", `Fullscreen, ${isOn ? "on" : "off"}`);
    fullscreen.replaceChildren(icon(isOn ? "exitFullscreen" : "enterFullscreen"));
  }

  function feedPointer(event) {
    const isTouchEnd = event.pointerType !== "mouse" && (event.type === "pointerup" || event.type === "pointercancel");
    const inRevealZone = !isTouchEnd && event.clientY <= REVEAL_ZONE_Y;
    const buttonHeld = !isTouchEnd && event.buttons > 0;
    if (
      isPresenting
      && !bar.isShown()
      && event.type === "pointermove"
      && !inRevealZone
      && !wasInRevealZone
      && !buttonHeld
      && !wasButtonHeld
      && timer === null
    ) {
      return;
    }
    wasInRevealZone = inRevealZone;
    wasButtonHeld = buttonHeld;
    step(() => {
      if (isTouchEnd) {
        bar.leave(now());
      } else {
        bar.pointer(event.clientX, event.clientY, window.innerWidth, event.buttons > 0, now());
      }
    });
  }

  // A mouse has hover to reveal the pill, and lets it go when it leaves, as the native toolbar
  // does; only a finger, a pen or the keyboard has no hover and so pins it.
  function pinPill(event) {
    if (event.pointerType === "mouse") {
      return;
    }
    step(() => bar.pin(true, now()));
  }

  popover.hidden = true;
  qualityPanel.hidden = true;
  micPanel.hidden = true;
  anchor.hidden = true;
  micAnchorDot.hidden = true;
  card.hidden = true;
  hint.textContent = VIEW_ONLY;
  startMachine();

  function renderSoundToggle() {
    const label = isSoundMuted ? "Unmute sound" : "Mute sound";
    soundToggle.setAttribute("aria-label", label);
    soundToggle.setAttribute("title", label);
    soundToggle.setAttribute("aria-pressed", String(isSoundMuted));
    soundToggle.replaceChildren(icon(isSoundMuted ? "soundMuted" : "sound"));
  }

  function renderPointerLock() {
    const label = `Pointer lock, ${isPointerLockOn ? "on" : "off"}`;
    pointerLockButton.setAttribute("aria-label", label);
    pointerLockButton.setAttribute("title", label);
    pointerLockButton.setAttribute("aria-pressed", String(isPointerLockOn));
    pointerLockButton.classList.toggle("is-active", isPointerLockOn);
  }

  statistics.addEventListener("click", () => setPopover(!isPopoverOpen));
  copyButton?.addEventListener("click", copyDiagnostics);
  qualityButton.setAttribute("aria-expanded", "false");
  qualityButton.addEventListener("click", () => setQualityOpen(!qualityOpen));
  soundToggle.addEventListener("click", () => {
    isSoundMuted = !isSoundMuted;
    renderSoundToggle();
    onSoundToggle?.(isSoundMuted);
  });
  function releasePtt() {
    if (!isPttHeld) return;
    isPttHeld = false;
    micPttButton.classList.remove("is-live");
    micTools?.onPttUp?.();
  }
  micToggle.addEventListener("pointerdown", (event) => {
    if (!micState?.offered || micState.isBlocked || micState.mode !== "ptt") return;
    isPttHeld = true;
    try {
      if (event?.pointerId !== undefined) micToggle.setPointerCapture?.(event.pointerId);
    } catch (_error) {
      // Ignore synthetic pointer capture failures.
    }
    micTools?.onPttDown?.();
  });
  micToggle.addEventListener("pointerup", releasePtt);
  micToggle.addEventListener("pointercancel", releasePtt);
  micToggle.addEventListener("lostpointercapture", releasePtt);
  micToggle.addEventListener("click", () => {
    if (!micState?.offered) return;
    if (micState.isBlocked) {
      setMicOpen(!micOpen);
      return;
    }
    if (micState.mode === "ptt") return;
    micTools?.onToggle?.();
  });
  micMenuButton.addEventListener("click", () => setMicOpen(!micOpen));
  micPowerButton.addEventListener("click", () => {
    if (!micState?.offered || micState.isBlocked) return;
    micTools?.onToggle?.();
  });
  micPttButton.addEventListener("pointerdown", (event) => {
    if (!micState?.offered || micState.isBlocked) return;
    isPttHeld = true;
    try {
      if (event?.pointerId !== undefined) micPttButton.setPointerCapture?.(event.pointerId);
    } catch (_error) {
      // Ignore synthetic pointer capture failures.
    }
    micPttButton.classList.add("is-live");
    micTools?.onPttDown?.();
  });
  micPttButton.addEventListener("pointerup", releasePtt);
  micPttButton.addEventListener("pointercancel", releasePtt);
  micPttButton.addEventListener("lostpointercapture", releasePtt);
  micPttButton.addEventListener("keydown", (event) => {
    if (event.repeat === true || !micState?.offered || micState.isBlocked) return;
    if (event.key === " " || event.key === "Enter") {
      event.preventDefault();
      isPttHeld = true;
      micPttButton.classList.add("is-live");
      micTools?.onPttDown?.();
    }
  });
  micPttButton.addEventListener("keyup", (event) => {
    if (event.key === " " || event.key === "Enter") {
      event.preventDefault();
      releasePtt();
    }
  });
  micPttButton.addEventListener("blur", releasePtt);
  micModeSelect.addEventListener("change", () => {
    micTools?.onModeChange?.(micModeSelect.value === "ptt" ? "ptt" : "toggle");
  });
  micDeviceSelect.addEventListener("change", () => {
    micTools?.onDeviceChange?.(micDeviceSelect.value);
  });
  micNoiseToggle.addEventListener("click", () => {
    const next = micNoiseToggle.getAttribute("aria-checked") !== "true";
    micTools?.onNoiseSuppressionChange?.(next);
  });
  micVoiceTrigger.addEventListener("click", () => {
    if (!micState?.canSendVoiceTrigger) return;
    micTools?.onVoiceTrigger?.();
  });
  pointerLockButton.addEventListener("click", () => {
    isPointerLockOn = !isPointerLockOn;
    renderPointerLock();
    onPointerLock?.(isPointerLockOn);
  });
  disconnect.addEventListener("click", () => onDisconnect());
  sound.addEventListener("click", () => {
    const run = onSound;
    onSound = null;
    sound.hidden = true;
    run?.();
  });
  routeOffer.addEventListener("click", () => onRoute?.());
  routeSwitch.addEventListener("click", () => {
    const run = onSwitch;
    onSwitch = null;
    run?.();
  });
  p2pAction.addEventListener("click", () => onP2pAction?.());
  fullscreen?.addEventListener("click", () => {
    const change = document.fullscreenElement
      ? document.exitFullscreen()
      : document.documentElement.requestFullscreen();
    // A refusal leaves the page as it was, and the button's label follows the page's state.
    change.catch(() => {});
  });
  document.addEventListener("fullscreenchange", () => {
    invalidatePillBounds();
    if (fullscreen) renderFullscreen();
  });
  window.addEventListener("resize", invalidatePillBounds);
  anchor.addEventListener("pointerdown", pinPill);
  anchor.addEventListener("click", pinPill);
  dock.addEventListener("focusin", () => {
    isFocusInside = true;
    holdOpen();
  });
  dock.addEventListener("focusout", () => {
    isFocusInside = false;
    holdOpen();
  });
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape") {
      setPopover(false);
      setQualityOpen(false);
      setMicOpen(false);
    } else if (event.key === "Tab") {
      isUsingKeyboard = true;
    } else if (event.repeat !== true && isMicToggleChord(event) && micState?.offered) {
      event.preventDefault();
      if (micState.isBlocked) setMicOpen(true);
      else micTools?.onToggle?.();
    }
  });
  for (const type of ["pointermove", "pointerup", "pointercancel"]) {
    window.addEventListener(type, feedPointer);
  }
  window.addEventListener("pointerdown", (event) => {
    isUsingKeyboard = false;
    if (!dock.contains(event.target)) {
      setPopover(false);
      if (!qualityPanel.contains(event.target)) setQualityOpen(false);
      if (!micPanel.contains(event.target)) setMicOpen(false);
    }
    feedPointer(event);
  });
  document.documentElement.addEventListener("mouseleave", () => step(() => bar.leave(now())));

  return {
    attachQuality(tools) {
      quality = tools.quality;
      qualityWords = tools.words;
      supportsSharp = tools.supportsSharp;
      qualityPanel.setAttribute("aria-label", qualityWords.quality);
      qualityButton.setAttribute("aria-label", qualityWords.quality);
      qualityButton.setAttribute("title", qualityWords.quality);
      qualityButton.hidden = false;
      invalidatePillBounds();
    },

    attachMic(tools) {
      micTools = tools;
      renderMic();
    },

    setMicState(state, { hasInputKeys = micHasInputKeys } = {}) {
      micState = state;
      micHasInputKeys = Boolean(hasInputKeys);
      renderMic();
    },

    setMicLevel(level) {
      const meterPct = Math.round(Math.max(0, Math.min(1, Number.isFinite(level) ? level : 0)) * 100);
      micMeter.value = meterPct;
      micMeter.setAttribute("value", String(meterPct));
    },
    /// Whether the session shows a picture: the first time, the pill peeks.
    setPresenting(is) {
      isPresenting = is;
      invalidatePillBounds();
      step(() => bar.presenting(is, now()));
      renderAnchor();
    },

    setInput(isGranted) {
      hint.textContent = isGranted ? CONTROLLING : VIEW_ONLY;
    },

    /// Shows or hides the pill and its anchor: they are for a link that is not over.
    setVisible(isVisible) {
      root.hidden = !isVisible;
      if (isVisible) {
        invalidatePillBounds();
      } else {
        setPopover(false);
        setQualityOpen(false);
        setMicOpen(false);
      }
    },

    setQualityCapability(isAvailable) {
      if (quality && qualityOpen) renderQuality();
    },

    setQualityState() {
      if (quality && qualityOpen) renderQuality();
    },

    /// Shows the control that turns the host's sound on: `run()` is called from the person's
    /// press, once, and the control goes.
    offerSound(run) {
      onSound = run;
      sound.hidden = false;
    },

    /// Shows or hides the toolbar mute toggle (used by Web Connect's seamless audio).
    setSoundToggle(isAvailable, muted = isSoundMuted) {
      isSoundMuted = Boolean(muted);
      renderSoundToggle();
      soundToggle.hidden = !isAvailable;
      invalidatePillBounds();
    },

    /// Shows or hides the opt-in relative pointer-lock toggle in the toolbar.
    setPointerLockAvailable(isAvailable, isOn = isPointerLockOn) {
      isPointerLockOn = Boolean(isOn);
      renderPointerLock();
      pointerLockButton.hidden = !isAvailable;
      invalidatePillBounds();
    },

    /// Shows the control that offers the route without the proxy: `run()` is called from each press, and the
    /// control stays until `withdrawRoute()`.
    offerRoute(label, run) {
      onRoute = run;
      routeOffer.textContent = label;
      routeOffer.hidden = false;
    },

    withdrawRoute() {
      onRoute = null;
      routeOffer.hidden = true;
    },

    /// Shows that the session is on the direct route, in `label`, with the control `switchLabel` beside it:
    /// `run()` is called from its first press. Both stay until `hideRoute()`.
    showRoute(label, switchLabel, run) {
      onSwitch = run;
      routeOn.textContent = label;
      routeSwitch.textContent = switchLabel;
      routeOn.hidden = false;
      routeSwitch.hidden = false;
    },

    hideRoute() {
      onSwitch = null;
      routeOn.hidden = true;
      routeSwitch.hidden = true;
    },

    /// Shows or updates the live WebRTC P2P route badge and its toggle/revoke action.
    setP2p({ visible, badge = "", isDirect = false, actionLabel = "", onAction = null }) {
      if (!visible) {
        onP2pAction = null;
        p2pBadge.hidden = true;
        p2pBadge.classList.remove("is-direct");
        p2pAction.hidden = true;
        return;
      }
      p2pBadge.textContent = badge;
      p2pBadge.classList.toggle("is-direct", Boolean(isDirect));
      p2pBadge.hidden = !badge;
      onP2pAction = onAction;
      p2pAction.textContent = actionLabel;
      p2pAction.hidden = !actionLabel || !onAction;
    },

    hideP2p() {
      onP2pAction = null;
      p2pBadge.hidden = true;
      p2pBadge.classList.remove("is-direct");
      p2pAction.hidden = true;
    },

    /// Says `text` in the page's line, as a new line each time, and takes it away `ms` later.
    notify(text, ms) {
      clearTimeout(noticeTimer);
      const line = make("p");
      line.textContent = text;
      notice.replaceChildren(line);
      noticeTimer = setTimeout(() => {
        noticeTimer = null;
        notice.replaceChildren();
      }, ms);
    },

    hideNotice() {
      clearTimeout(noticeTimer);
      noticeTimer = null;
      notice.replaceChildren();
    },

    /// A new session: the pill is shown again until its first picture.
    reset() {
      onSound = null;
      sound.hidden = true;
      soundToggle.hidden = true;
      micToggle.hidden = true;
      micMenuButton.hidden = true;
      micAnchorDot.hidden = true;
      micState = null;
      micHasInputKeys = false;
      isPttHeld = false;
      micMeter.value = 0;
      micMeter.setAttribute("value", "0");
      pointerLockButton.hidden = true;
      onP2pAction = null;
      p2pBadge.hidden = true;
      p2pBadge.classList.remove("is-direct");
      p2pAction.hidden = true;
      setPopover(false);
      setQualityOpen(false);
      setMicOpen(false);
      quality?.disconnect();
      isPresenting = false;
      hint.textContent = VIEW_ONLY;
      startMachine();
    },

    /// A press reached the picture.
    pictureTouched() {
      step(() => bar.desktopClick(now()));
    },

    /// `actions` are `{ label, isPrimary, isCancel, run }`; `details` are further paragraphs shown under the
    /// message, which describe the card to a screen reader. Escape runs the `isCancel` action. Answers the
    /// card's number, for `hideCard`.
    showCard(text, actions, details = []) {
      const message = make("p");
      message.textContent = text;
      const lines = details.map((line, at) => {
        const node = make("p", "detail");
        node.id = `card-detail-${at}`;
        node.textContent = line;
        return node;
      });
      const row = make("div", "actions");
      const buttons = actions.map((action) => {
        const node = make("button", action.isPrimary ? "primary" : "");
        node.setAttribute("type", "button");
        node.textContent = action.label;
        node.addEventListener("click", () => action.run());
        return node;
      });
      row.append(...buttons);
      card.setAttribute("aria-label", text);
      if (lines.length > 0) {
        card.setAttribute("aria-describedby", lines.map((node) => node.id).join(" "));
      } else {
        card.removeAttribute("aria-describedby");
      }
      cancelAction = actions.find((action) => action.isCancel) ?? null;
      card.replaceChildren(message, ...lines, row);
      card.hidden = false;
      (buttons.find((_, at) => actions[at].isPrimary) ?? buttons[0])?.focus();
      cardShown += 1;
      return cardShown;
    },

    /// A card that asks for a password: `submit(text)` is called with what was typed when the
    /// person presses Connect or Enter.
    askPassword(text, submit) {
      const message = make("p");
      message.textContent = text;
      const form = make("form", "actions");
      const field = make("input");
      field.setAttribute("type", "password");
      field.setAttribute("autocomplete", "current-password");
      field.setAttribute("aria-label", "Connection password");
      field.setAttribute("maxlength", "256");
      const connect = make("button", "primary");
      connect.setAttribute("type", "submit");
      connect.textContent = "Connect";
      form.addEventListener("submit", (event) => {
        event.preventDefault();
        const typed = field.value;
        field.value = "";
        submit(typed);
      });
      form.append(field, connect);
      card.setAttribute("aria-label", text);
      card.removeAttribute("aria-describedby");
      cancelAction = null;
      cardShown += 1;
      card.replaceChildren(message, form);
      card.hidden = false;
      field.focus();
    },

    /// Hides the card shown, or, given a card's number, that card only while it is the one shown.
    hideCard(shown) {
      if (shown !== undefined && shown !== cardShown) return;
      card.removeAttribute("aria-describedby");
      cancelAction = null;
      card.hidden = true;
      card.replaceChildren();
    },
  };
}
