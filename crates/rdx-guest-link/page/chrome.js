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
const POINTER_LOCK_TITLE_OFF = "Pointer lock, off — lock cursor on right/middle drag for relative mouse input";
const POINTER_LOCK_TITLE_ON = "Pointer lock, on — right/middle drag locks cursor for relative mouse input (Esc to release)";
const MIC_SETTINGS_LABEL = "Microphone settings";

const ICONS = {
  statistics: ["M2.5 11.5A5.5 5.5 0 0 1 13.5 11.5", "M8 11.5L10.6 7.2"],
  quality: [
    "M2.5 5H4.5",
    "M4.5 5A1.5 1.5 0 1 0 7.5 5A1.5 1.5 0 1 0 4.5 5",
    "M7.5 5H13.5",
    "M2.5 11H8.5",
    "M8.5 11A1.5 1.5 0 1 0 11.5 11A1.5 1.5 0 1 0 8.5 11",
    "M11.5 11H13.5",
  ],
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
  keyboard: [
    "M2 4.5H14V11.5H2Z",
    "M4.5 7H5.5",
    "M7.5 7H8.5",
    "M10.5 7H11.5",
    "M5.5 9.5H10.5",
  ],
  eye: [
    "M1.5 8C3 5 5.3 3.5 8 3.5C10.7 3.5 13 5 14.5 8C13 11 10.7 12.5 8 12.5C5.3 12.5 3 11 1.5 8Z",
    "M6.5 8A1.5 1.5 0 1 0 9.5 8A1.5 1.5 0 1 0 6.5 8",
  ],
  eyeOff: [
    "M1.5 8C3 5 5.3 3.5 8 3.5C10.7 3.5 13 5 14.5 8C13 11 10.7 12.5 8 12.5C5.3 12.5 3 11 1.5 8Z",
    "M2.5 2.5L13.5 13.5",
  ],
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

export function createChrome({ onDisconnect, getStats, onPointerLock, onSoundToggle, onCopyDiagnostics = null, onStatsOpenChange = null }) {
  let quality = null;
  let qualityWords = null;
  let supportsSharp = false;
  let micTools = null;
  let micState = null;
  let micHasInputKeys = false;
  let lastMicIcon = "micOff";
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
  const card = make("dialog", "card");
  let cancelAction = null;
  let cardShown = 0;

  function openCard() {
    card.hidden = false;
    if (typeof card.showModal === "function") {
      if (!card.open) {
        try {
          card.showModal();
        } catch (_error) {
          card.setAttribute("open", "");
          card.open = true;
        }
      }
    } else {
      card.setAttribute("open", "");
      card.open = true;
    }
  }

  function closeCard() {
    if (typeof card.close === "function" && card.open) {
      try {
        card.close();
      } catch (_error) {
      }
    }
    card.removeAttribute("open");
    card.open = false;
    card.hidden = true;
  }

  card.addEventListener("cancel", (event) => {
    event.preventDefault();
    if (cancelAction !== null) {
      cancelAction.run();
    }
  });
  card.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && !event.defaultPrevented && cancelAction !== null) {
      event.preventDefault();
      cancelAction.run();
    }
  });
  const qualityPanel = make("section", "quality-panel");
  const micPanel = make("section", "mic-panel");

  const statistics = button("", "Statistics", "statistics");
  statistics.setAttribute("aria-expanded", "false");
  const qualityButton = button("", "", "quality");
  qualityButton.hidden = true;
  const soundToggle = button("", "Mute sound", "sound");
  soundToggle.setAttribute("aria-pressed", "false");
  soundToggle.hidden = true;
  let isSoundMuted = false;
  const micToggle = button("mic-toggle", "Microphone", "micOff");
  micToggle.setAttribute("aria-pressed", "false");
  micToggle.hidden = true;
  const micMenuButton = button("mic-menu", MIC_SETTINGS_LABEL, "micMenu");
  micMenuButton.setAttribute("aria-haspopup", "true");
  micMenuButton.setAttribute("aria-expanded", "false");
  micMenuButton.hidden = true;
  const keyboardButton = button("keyboard-toggle", "Keyboard", "keyboard");
  keyboardButton.setAttribute("aria-pressed", "false");
  keyboardButton.hidden = true;
  const imeInput = make("input", "ime-input");
  imeInput.setAttribute("type", "text");
  imeInput.setAttribute("autocomplete", "off");
  imeInput.setAttribute("autocorrect", "off");
  imeInput.setAttribute("autocapitalize", "off");
  imeInput.setAttribute("spellcheck", "false");
  imeInput.setAttribute("enterkeyhint", "send");
  imeInput.setAttribute("aria-label", "Remote keyboard");
  imeInput.tabIndex = -1;
  const pointerLockButton = button("", "Pointer lock, off", "pointerLock");
  pointerLockButton.setAttribute("title", POINTER_LOCK_TITLE_OFF);
  pointerLockButton.setAttribute("aria-pressed", "false");
  pointerLockButton.hidden = true;
  let isPointerLockOn = false;
  const disconnect = button("disconnect", "Disconnect", "disconnect");
  pill.append(qualityButton, soundToggle, micToggle, micMenuButton, keyboardButton, pointerLockButton, statistics);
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
  const sound = make("button", "sound");
  const soundLabel = make("span");
  soundLabel.textContent = SOUND_LABEL;
  sound.setAttribute("type", "button");
  sound.setAttribute("aria-label", SOUND_LABEL);
  sound.append(icon("sound"), soundLabel);
  sound.hidden = true;
  let onSound = null;
  const routeOffer = make("button", "route-offer");
  routeOffer.setAttribute("type", "button");
  routeOffer.setAttribute("aria-haspopup", "dialog");
  routeOffer.hidden = true;
  let onRoute = null;
  const routePill = make("div", "status-pill route-pill");
  routePill.hidden = true;
  const routeOn = make("p", "route-on");
  routeOn.setAttribute("role", "status");
  routeOn.hidden = true;
  const routeSwitch = make("button", "route-switch");
  routeSwitch.setAttribute("type", "button");
  routeSwitch.hidden = true;
  routePill.append(routeOn, routeSwitch);
  let onSwitch = null;
  const p2pPill = make("div", "status-pill p2p-pill");
  p2pPill.hidden = true;
  const p2pBadge = make("p", "p2p-badge");
  p2pBadge.setAttribute("role", "status");
  p2pBadge.hidden = true;
  const p2pAction = make("button", "p2p-action");
  p2pAction.setAttribute("type", "button");
  p2pAction.hidden = true;
  p2pPill.append(p2pBadge, p2pAction);
  let onP2pAction = null;
  const cornerStatus = make("div", "corner-status");
  cornerStatus.hidden = true;
  cornerStatus.append(routePill, p2pPill);
  const notice = make("div", "notice");
  notice.setAttribute("role", "status");
  let noticeTimer = null;
  const corner = make("div", "corner");
  corner.append(sound, routeOffer, cornerStatus, notice);
  root.append(anchor, micAnchorDot, dock, corner);
  document.body.append(root, card, imeInput);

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

  let qualityControls = null;

  function controlRow(label, input, value = null) {
    const row = make(input.tagName === "DIV" ? "div" : "label", "quality-row");
    const name = make("span");
    name.textContent = label;
    const control = make("span", "quality-control");
    control.append(input);
    if (value) control.append(value);
    row.append(name, control);
    qualityRows.append(row);
    return { row, name, input };
  }

  function syncOptions(select, items) {
    const existing = select.children;
    let same = existing.length === items.length;
    if (same) {
      for (let i = 0; i < items.length; i += 1) {
        if (existing[i].value !== String(items[i][0]) || existing[i].textContent !== items[i][1]) {
          same = false;
          break;
        }
      }
    }
    if (same) return;
    if (existing.length > items.length) {
      if (typeof existing[existing.length - 1].remove === "function") {
        while (existing.length > items.length) {
          existing[existing.length - 1].remove();
        }
      } else {
        select.replaceChildren(...existing.slice(0, items.length));
      }
    }
    for (let i = 0; i < items.length; i += 1) {
      const valueStr = String(items[i][0]);
      const text = items[i][1];
      let item = select.children[i];
      if (!item) {
        item = document.createElement("option");
        select.append(item);
      }
      if (item.value !== valueStr) item.value = valueStr;
      if (item.textContent !== text) item.textContent = text;
    }
  }

  function priorityLabels() {
    return [
      qualityWords.performance,
      qualityWords.leaningPerformance,
      qualityWords.balanced,
      qualityWords.leaningQuality,
      qualityWords.qualityPriority,
    ];
  }

  function changeQuality(changes) {
    if (quality.change(changes)) qualityNotice.textContent = qualityWords.applying;
  }

  function ensureQualityControls() {
    if (qualityControls) return qualityControls;
    const mode = document.createElement("select");
    const modeRow = controlRow("", mode);
    mode.addEventListener("change", () => changeQuality({ manual: mode.value === "true" }));

    const presets = make("div", "quality-presets");
    const presetButtons = [];
    for (const presetValue of ["Native", "SharpText", "SmoothMotion", "LowBandwidth"]) {
      const item = make("button", "quality-preset");
      item.type = "button";
      item.addEventListener("click", () => {
        quality.applyPreset(presetValue);
        renderQuality({ forceValues: true });
      });
      presets.append(item);
      presetButtons.push([presetValue, item]);
    }
    const presetsRow = controlRow("", presets);

    const priority = document.createElement("input");
    const priorityValue = make("output", "quality-value");
    priority.type = "range";
    priority.min = "0";
    priority.max = "4";
    priority.step = "1";
    const priorityRow = controlRow("", priority, priorityValue);
    priority.addEventListener("input", () => {
      priorityValue.textContent = priorityLabels()[Number(priority.value)];
      changeQuality({ priority: Number(priority.value) });
    });

    const scale = document.createElement("input");
    const scaleValue = make("output", "quality-value");
    scale.type = "range";
    scale.min = "100";
    scale.max = "1000";
    scale.step = "50";
    const scaleRow = controlRow("", scale, scaleValue);
    scale.addEventListener("input", () => {
      scaleValue.textContent = `${Number(scale.value) / 10} %`;
      changeQuality({ scale_permille: Number(scale.value) });
    });

    const fps = document.createElement("select");
    const fpsRow = controlRow("", fps);
    fps.addEventListener("change", () => changeQuality({ max_fps: Number(fps.value) }));

    const bitrate = document.createElement("select");
    const bitrateRow = controlRow("", bitrate);
    bitrate.addEventListener("change", () => changeQuality({ max_bitrate_kbps: Number(bitrate.value) }));

    const audio = document.createElement("input");
    audio.type = "checkbox";
    const audioRow = controlRow("", audio);
    audio.addEventListener("change", () => changeQuality({ reduce_audio: audio.checked }));

    const filter = document.createElement("select");
    const filterRow = controlRow("", filter);
    filter.addEventListener("change", () => quality.setFilter(filter.value));

    const effective = make("p", "quality-effective");
    effective.hidden = true;
    qualityRows.append(effective);

    qualityControls = {
      modeRow,
      mode,
      presetsRow,
      presetButtons,
      priorityRow,
      priority,
      priorityValue,
      scaleRow,
      scale,
      scaleValue,
      fpsRow,
      fps,
      bitrateRow,
      bitrate,
      audioRow,
      audio,
      filterRow,
      filter,
      effective,
    };
    return qualityControls;
  }

  function renderQuality({ forceValues = false } = {}) {
    if (!quality) return;
    const controls = ensureQualityControls();
    const available = quality.available();
    const settings = quality.requested();
    const current = quality.effective();
    const isActive = (el) => !forceValues && document.activeElement === el;

    qualityTitle.textContent = qualityWords.quality;
    qualityNotice.textContent = available
      ? (quality.pending() ? qualityWords.applying : "")
      : qualityWords.hostUnsupported;

    controls.modeRow.name.textContent = qualityWords.mode;
    syncOptions(controls.mode, [
      [false, qualityWords.auto],
      [true, qualityWords.manual],
    ]);
    if (!isActive(controls.mode)) controls.mode.value = String(settings.manual);
    controls.mode.disabled = !available;

    controls.presetsRow.name.textContent = qualityWords.presets;
    const nativeSize = current ? ` ${current.native_width}×${current.native_height}` : "";
    const presetLabels = {
      Native: qualityWords.native + nativeSize,
      SharpText: qualityWords.sharpText,
      SmoothMotion: qualityWords.smoothMotion,
      LowBandwidth: qualityWords.lowBandwidth,
    };
    for (const [presetValue, item] of controls.presetButtons) {
      item.textContent = presetLabels[presetValue];
      item.disabled = !available;
    }

    const priorities = priorityLabels();
    controls.priorityRow.name.textContent = qualityWords.priority;
    if (!isActive(controls.priority)) {
      controls.priority.value = String(settings.priority);
      controls.priorityValue.textContent = priorities[settings.priority];
    }
    controls.priority.disabled = !available;

    controls.scaleRow.name.textContent = qualityWords.resolution;
    if (!isActive(controls.scale)) {
      controls.scale.value = String(settings.scale_permille);
      controls.scaleValue.textContent = `${settings.scale_permille / 10} %`;
    }
    controls.scale.disabled = !available;

    controls.fpsRow.name.textContent = qualityWords.frameRate;
    syncOptions(
      controls.fps,
      [0, 15, 30, 60, 120].map((value) => [value, value === 0 ? qualityWords.noLimit : `${value} fps`]),
    );
    if (!isActive(controls.fps)) controls.fps.value = String(settings.max_fps);
    controls.fps.disabled = !available;

    controls.bitrateRow.name.textContent = qualityWords.bitrate;
    syncOptions(
      controls.bitrate,
      [0, 1000, 2000, 4000, 8000, 16000].map((value) => [value, value === 0 ? qualityWords.noLimit : `${value / 1000} Mbps`]),
    );
    if (!isActive(controls.bitrate)) controls.bitrate.value = String(settings.max_bitrate_kbps);
    controls.bitrate.disabled = !available || current?.bitrate_kbps === 0;

    controls.audioRow.name.textContent = qualityWords.reduceSound;
    if (!isActive(controls.audio)) controls.audio.checked = settings.reduce_audio;
    controls.audio.disabled = !available || current?.audio === 0;

    controls.filterRow.name.textContent = qualityWords.filter;
    const filterItems = [
      ["auto", qualityWords.filterAuto],
      ["bilinear", qualityWords.filterBilinear],
    ];
    if (supportsSharp) filterItems.push(["sharp", qualityWords.filterSharp]);
    syncOptions(controls.filter, filterItems);
    if (!isActive(controls.filter)) controls.filter.value = quality.filter();

    if (current) {
      const audioText = [qualityWords.soundUnavailable, qualityWords.soundFull, qualityWords.soundReduced, qualityWords.soundPaused][current.audio];
      const target = current.bitrate_kbps === 0 ? qualityWords.unavailable : `${current.bitrate_kbps / 1000} Mbps`;
      controls.effective.textContent = `${qualityWords.currentOutput} ${current.width}×${current.height} · ${qualityWords.enforcedFrameLimit} ${current.fps} fps · ${qualityWords.targetBitrate} ${target} · ${audioText}`;
      controls.effective.hidden = false;
    } else {
      controls.effective.textContent = "";
      controls.effective.hidden = true;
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
      micMenuButton.setAttribute("aria-label", MIC_SETTINGS_LABEL);
      micMenuButton.setAttribute("title", MIC_SETTINGS_LABEL);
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
    const nextMicIcon = isOn ? "mic" : "micOff";
    if (nextMicIcon !== lastMicIcon) {
      lastMicIcon = nextMicIcon;
      micToggle.replaceChildren(icon(nextMicIcon));
    }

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
    syncOptions(micModeSelect, [
      ["toggle", words.continuous],
      ["ptt", words.holdToTalk],
    ]);
    const nextMicMode = state.mode === "ptt" ? "ptt" : "toggle";
    if (document.activeElement !== micModeSelect && micModeSelect.value !== nextMicMode) {
      micModeSelect.value = nextMicMode;
    }
    micModeSelect.disabled = isBlocked;

    micDeviceLabel.textContent = words.inputDevice;
    const deviceOptions = [["", words.defaultInput]];
    for (const dev of state.devices ?? []) {
      deviceOptions.push([dev.deviceId, dev.label]);
    }
    syncOptions(micDeviceSelect, deviceOptions);
    const nextDeviceId = state.selectedDeviceId ?? "";
    if (document.activeElement !== micDeviceSelect && micDeviceSelect.value !== nextDeviceId) {
      micDeviceSelect.value = nextDeviceId;
    }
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
    step(() => bar.interactionOpen(isPopoverOpen || qualityOpen || micOpen || (isUsingKeyboard && isFocusInside), now()));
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
    onStatsOpenChange?.(isOpen);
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
      setPopover(false);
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
    const label = `Fullscreen, ${isOn ? "on" : "off"}`;
    fullscreen.setAttribute("aria-label", label);
    fullscreen.setAttribute("title", label);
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
    pointerLockButton.setAttribute("title", isPointerLockOn ? POINTER_LOCK_TITLE_ON : POINTER_LOCK_TITLE_OFF);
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
  function syncCornerStatus() {
    routePill.hidden = routeOn.hidden && routeSwitch.hidden;
    p2pPill.hidden = p2pBadge.hidden && p2pAction.hidden;
    cornerStatus.hidden = routePill.hidden && p2pPill.hidden;
  }

  function renderKeyboardButton(isActive) {
    const active = Boolean(isActive);
    keyboardButton.setAttribute("aria-pressed", String(active));
    keyboardButton.classList.toggle("is-active", active);
  }

  keyboardButton.addEventListener("click", () => {
    if (document.activeElement === imeInput) {
      imeInput.blur?.();
      renderKeyboardButton(false);
    } else {
      imeInput.focus?.({ preventScroll: true });
      renderKeyboardButton(true);
    }
  });
  imeInput.addEventListener("focus", () => renderKeyboardButton(true));
  imeInput.addEventListener("blur", () => renderKeyboardButton(false));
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

    setPresenting(is) {
      isPresenting = is;
      invalidatePillBounds();
      step(() => bar.presenting(is, now()));
      renderAnchor();
    },

    setInput(isGranted) {
      hint.textContent = isGranted ? CONTROLLING : VIEW_ONLY;
    },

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

    offerSound(run) {
      onSound = run;
      sound.hidden = false;
    },

    setSoundToggle(isAvailable, muted = isSoundMuted) {
      isSoundMuted = Boolean(muted);
      renderSoundToggle();
      soundToggle.hidden = !isAvailable;
      invalidatePillBounds();
    },

    setPointerLockAvailable(isAvailable, isOn = isPointerLockOn) {
      isPointerLockOn = Boolean(isOn);
      renderPointerLock();
      pointerLockButton.hidden = !isAvailable;
      invalidatePillBounds();
    },

    setKeyboardAvailable(isAvailable) {
      const visible = Boolean(isAvailable);
      keyboardButton.hidden = !visible;
      if (!visible && document.activeElement === imeInput) {
        imeInput.blur?.();
        renderKeyboardButton(false);
      }
      invalidatePillBounds();
    },

    getMobileInput() {
      return imeInput;
    },

    offerRoute(label, run) {
      onRoute = run;
      routeOffer.textContent = label;
      routeOffer.hidden = false;
    },

    withdrawRoute() {
      onRoute = null;
      routeOffer.hidden = true;
    },

    showRoute(label, switchLabel, run) {
      onSwitch = run;
      routeOn.textContent = label;
      routeSwitch.textContent = switchLabel;
      routeOn.hidden = false;
      routeSwitch.hidden = false;
      syncCornerStatus();
    },

    hideRoute() {
      onSwitch = null;
      routeOn.hidden = true;
      routeSwitch.hidden = true;
      syncCornerStatus();
    },

    setP2p({ visible, badge = "", isDirect = false, actionLabel = "", onAction = null }) {
      if (!visible) {
        onP2pAction = null;
        p2pBadge.hidden = true;
        p2pBadge.classList.remove("is-direct");
        p2pPill.classList.remove("is-direct");
        p2pAction.hidden = true;
        syncCornerStatus();
        return;
      }
      p2pBadge.textContent = badge;
      p2pBadge.classList.toggle("is-direct", Boolean(isDirect));
      p2pPill.classList.toggle("is-direct", Boolean(isDirect));
      p2pBadge.hidden = !badge;
      onP2pAction = onAction;
      p2pAction.textContent = actionLabel;
      p2pAction.hidden = !actionLabel || !onAction;
      syncCornerStatus();
    },

    hideP2p() {
      onP2pAction = null;
      p2pBadge.hidden = true;
      p2pBadge.classList.remove("is-direct");
      p2pPill.classList.remove("is-direct");
      p2pAction.hidden = true;
      syncCornerStatus();
    },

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
      keyboardButton.hidden = true;
      renderKeyboardButton(false);
      imeInput.value = "";
      if (document.activeElement === imeInput) imeInput.blur?.();
      pointerLockButton.hidden = true;
      onP2pAction = null;
      p2pBadge.hidden = true;
      p2pBadge.classList.remove("is-direct");
      p2pPill.classList.remove("is-direct");
      p2pAction.hidden = true;
      syncCornerStatus();
      setPopover(false);
      setQualityOpen(false);
      setMicOpen(false);
      quality?.disconnect();
      isPresenting = false;
      hint.textContent = VIEW_ONLY;
      startMachine();
    },

    pictureTouched() {
      step(() => bar.desktopClick(now()));
    },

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
      if (actions.length === 0) {
        card.setAttribute("aria-busy", "true");
      } else {
        card.removeAttribute("aria-busy");
      }
      cancelAction = actions.find((action) => action.isCancel) ?? null;
      card.replaceChildren(message, ...lines, row);
      openCard();
      (buttons.find((_, at) => actions[at].isPrimary) ?? buttons[0])?.focus();
      cardShown += 1;
      return cardShown;
    },

    askPassword(text, submit) {
      const message = make("p");
      message.textContent = text;
      const form = make("form", "actions");
      const fieldWrap = make("div", "password-field");
      const field = make("input");
      field.setAttribute("type", "password");
      field.type = "password";
      field.setAttribute("autocomplete", "current-password");
      field.setAttribute("aria-label", "Connection password");
      field.setAttribute("maxlength", "256");
      const toggle = make("button", "password-toggle");
      toggle.setAttribute("type", "button");
      toggle.setAttribute("aria-label", "Show password");
      toggle.setAttribute("aria-pressed", "false");
      toggle.setAttribute("title", "Show password");
      toggle.append(icon("eye"));
      let isPasswordShown = false;
      toggle.addEventListener("click", () => {
        isPasswordShown = !isPasswordShown;
        const nextType = isPasswordShown ? "text" : "password";
        field.setAttribute("type", nextType);
        field.type = nextType;
        const label = isPasswordShown ? "Hide password" : "Show password";
        toggle.setAttribute("aria-label", label);
        toggle.setAttribute("aria-pressed", String(isPasswordShown));
        toggle.setAttribute("title", label);
        toggle.replaceChildren(icon(isPasswordShown ? "eyeOff" : "eye"));
        field.focus?.();
      });
      fieldWrap.append(field, toggle);
      const connect = make("button", "primary");
      connect.setAttribute("type", "submit");
      connect.textContent = "Connect";
      let isSubmitting = false;
      const thisCard = cardShown + 1;
      form.addEventListener("submit", (event) => {
        event.preventDefault();
        if (isSubmitting) return;
        isSubmitting = true;
        const typed = field.value;
        field.value = "";
        field.disabled = true;
        toggle.disabled = true;
        connect.disabled = true;
        form.setAttribute("aria-busy", "true");
        card.setAttribute("aria-busy", "true");
        Promise.resolve(submit(typed)).finally(() => {
          isSubmitting = false;
          if (cardShown === thisCard) {
            form.removeAttribute("aria-busy");
            card.removeAttribute("aria-busy");
            field.disabled = false;
            toggle.disabled = false;
            connect.disabled = false;
          }
        });
      });
      form.append(fieldWrap, connect);
      card.setAttribute("aria-label", text);
      card.removeAttribute("aria-describedby");
      card.removeAttribute("aria-busy");
      cancelAction = null;
      cardShown = thisCard;
      card.replaceChildren(message, form);
      openCard();
      field.focus();
    },

    hideCard(shown) {
      if (shown !== undefined && shown !== cardShown) return;
      card.removeAttribute("aria-describedby");
      card.removeAttribute("aria-busy");
      cancelAction = null;
      closeCard();
      card.replaceChildren();
    },
  };
}
