//! What the session window's chrome shows, as plain values made from the core's state and
//! its words: the pill's buttons, the rows of each popover, the state card.
//!
//! The macOS app has the same model in `SessionModel`; this follows it row for row, so that
//! the two shells offer the same things in the same order. Every sentence is the core's
//! (`pill_label`, `pill_command_label`, `pill_hint_for`, `card_title`, `card_sentence`) or a word
//! of [`super::words`]. A row names what it does as a [`RowAction`], not as a closure, so the
//! window can do it with nothing of the model borrowed.

use std::collections::BTreeSet;

use rdx_viewer_core::facade::{
    card_actions, card_button_title, card_sentence, card_title, clipboard_outcome, codec_choices,
    codec_label, codec_note, decodable_codec, forgetting_card_actions, frame_rate_cap_label,
    frame_rate_caps, mic_note, notice_sentence, path_word, pill_command_label, pill_controls,
    pill_end_stream_label, pill_hint_for, pill_label, sound_note, stat_rows, AgentPill, AudioState,
    CardAction, CursorMode, DisplayList, HostKeyForgetting, HostPlatform, InputState, MicMode,
    MicUiState, NoticeAction, PathInfo, PathWord, PillCommand, PillControl, QualityAvailability,
    QualityMode, QualityNotice, QualityPreset, QualitySettings, QualityStatus, SessionState,
    SessionStats, ShortcutKeys, SoundPoint, StatRow, VideoCodec,
};

use super::clipboard::ClipboardProgress;
use super::displays;
use super::send_keys::{self, HostKind, LatchedModifier};
use super::words;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PillKind {
    /// The headed agent's: Stop, or Resume once the owner paused it.
    Agent,
    Path,
    Quality,
    Keyboard,
    Clipboard,
    Sound,
    Microphone,
    Display,
    Fullscreen,
    Disconnect,
}

impl PillKind {
    /// The popover a button opens, if it opens one.
    pub fn popover(self) -> Option<Popover> {
        match self {
            PillKind::Path => Some(Popover::Path),
            PillKind::Quality => Some(Popover::Quality),
            PillKind::Keyboard => Some(Popover::Keyboard),
            PillKind::Clipboard => Some(Popover::Clipboard),
            PillKind::Sound => Some(Popover::Sound),
            PillKind::Microphone => Some(Popover::Microphone),
            PillKind::Display => Some(Popover::Display),
            PillKind::Agent | PillKind::Fullscreen | PillKind::Disconnect => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Popover {
    Path,
    Quality,
    Keyboard,
    Clipboard,
    Sound,
    Microphone,
    Display,
}

/// The icon face's glyphs (Segoe Fluent Icons), one for each button.
const GLYPH_DOT: char = '\u{25CF}';
const GLYPH_QUALITY: char = '\u{E9D9}';
const GLYPH_KEYBOARD: char = '\u{E765}';
const GLYPH_CLIPBOARD: char = '\u{E77F}';
const GLYPH_SOUND: char = '\u{E767}';
const GLYPH_MUTED: char = '\u{E74F}';
const GLYPH_MIC: char = '\u{E720}';
const GLYPH_MIC_OFF: char = '\u{EC54}';
const GLYPH_DISPLAY: char = '\u{E7F4}';
const GLYPH_ENTER_FULLSCREEN: char = '\u{E740}';
const GLYPH_LEAVE_FULLSCREEN: char = '\u{E73F}';
const GLYPH_DISCONNECT: char = '\u{E711}';

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PillItem {
    pub kind: PillKind,
    pub glyph: char,
    /// Only the path control and the agent's have text.
    pub text: Option<String>,
    pub spoken: String,
    pub is_amber: bool,
    /// True when the control represents a live active microphone (renders red live accent).
    pub is_live: bool,
}

/// A slider row: whole numbers from `min` to `max` in steps of `step`, and the words for
/// where it stands. The words are not part of the row's shape: they change as it moves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SliderRow {
    pub min: u32,
    pub max: u32,
    pub step: u32,
    pub large_step: u32,
    pub value: u32,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowStyle {
    Toggle(bool),
    Radio(bool),
    Button,
    Slider(SliderRow),
    /// Read-only live level meter in percent (`0..=100`), used in the Microphone popover.
    Meter(u32),
}

/// One local audio capture device listed in the Microphone popover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicInputDevice {
    pub id: String,
    pub name: String,
}

/// Complete snapshot of the Microphone popover state for native shells.
#[derive(Clone, Debug, PartialEq)]
pub struct MicPopoverState {
    pub state: MicUiState,
    pub is_active: bool,
    pub mode: MicMode,
    pub level: f32,
    pub devices: Vec<MicInputDevice>,
    pub selected_device_id: Option<String>,
    pub noise_suppression: bool,
    pub note: Option<String>,
}

/// The quality setting a slider moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualityField {
    Scale,
    Priority,
    MaxFps,
    MaxBitrate,
}

/// The frame-rate limits the slider offers, in frames a second; 0 is none.
pub const FPS_STOPS: [u8; 5] = [0, 15, 30, 60, 120];
/// The bitrate limits the slider offers, in kilobits a second; 0 is none.
pub const BITRATE_STOPS_KBPS: [u32; 6] = [0, 1000, 2000, 4000, 8000, 16_000];
/// The resolution slider's steps, in percent of the host's native long edge.
const SCALE_STEP_PERCENT: u32 = 5;
const SCALE_LOWEST_PERCENT: u32 = 10;
/// The host captures no fewer pixels along the long edge than this (its floor).
const HOST_FLOOR_PIXELS: u32 = 960;
const PRIORITY_STOPS: u8 = 4;

impl QualityField {
    pub fn text(self, settings: QualitySettings) -> String {
        match self {
            Self::Scale => words::quality_percent(u32::from(settings.scale_permille) / 10),
            Self::Priority => priority_slider(settings).text,
            Self::MaxFps => fps_slider(settings).text,
            Self::MaxBitrate => bitrate_slider(settings).text,
        }
    }

    /// `settings` with this field set to what slider value `value` stands for: the percent of
    /// the host's native long edge, the priority itself, or the index of a limit's stop.
    pub fn apply(self, settings: QualitySettings, value: u32) -> QualitySettings {
        match self {
            QualityField::Scale => QualitySettings {
                scale_permille: u16::try_from(value.clamp(1, 100) * 10).unwrap_or(1000),
                ..settings
            },
            QualityField::Priority => QualitySettings {
                priority: u8::try_from(value).map_or(PRIORITY_STOPS, |p| p.min(PRIORITY_STOPS)),
                ..settings
            },
            QualityField::MaxFps => QualitySettings {
                max_fps: stop(&FPS_STOPS, value),
                ..settings
            },
            QualityField::MaxBitrate => QualitySettings {
                max_bitrate_kbps: stop(&BITRATE_STOPS_KBPS, value),
                ..settings
            },
        }
    }
}

/// The volume slider's range and steps, in percent of full.
const VOLUME_FULL_PERCENT: u32 = 100;
const VOLUME_STEP_PERCENT: u32 = 5;

/// A gain from 0 to 1 as the volume slider's percent; outside that range the nearest end.
fn volume_percent(volume: f32) -> u32 {
    let gain = if volume.is_nan() {
        0.0
    } else {
        volume.clamp(0.0, 1.0)
    };
    (gain * VOLUME_FULL_PERCENT as f32).round() as u32
}

/// The gain the volume slider's `percent` stands for, from 0 to 1.
pub fn volume_gain(percent: u32) -> f32 {
    percent.min(VOLUME_FULL_PERCENT) as f32 / VOLUME_FULL_PERCENT as f32
}

/// The stop at slider index `index`; past the last is the last.
fn stop<T: Copy>(stops: &[T], index: u32) -> T {
    let last = stops.len() - 1;
    stops[usize::try_from(index).map_or(last, |index| index.min(last))]
}

/// The index of the stop nearest `value`.
fn nearest_stop<T: Copy + Into<u32>>(stops: &[T], value: u32) -> u32 {
    let nearest = stops
        .iter()
        .enumerate()
        .min_by_key(|(_, stop)| {
            let stop: u32 = (**stop).into();
            stop.abs_diff(value)
        })
        .map_or(0, |(index, _)| index);
    u32::try_from(nearest).unwrap_or(0)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ScaleMode {
    #[default]
    Fit,
    ActualSize,
    Fill,
}

impl ScaleMode {
    pub const ALL: [ScaleMode; 3] = [Self::Fit, Self::ActualSize, Self::Fill];

    pub fn next(self) -> Self {
        match self {
            Self::Fit => Self::ActualSize,
            Self::ActualSize => Self::Fill,
            Self::Fill => Self::Fit,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Fit => "Fit",
            Self::ActualSize => "1:1",
            Self::Fill => "Fill",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Fit => "scale-mode-fit",
            Self::ActualSize => "scale-mode-actual",
            Self::Fill => "scale-mode-fill",
        }
    }
}

/// What a row does when it is chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowAction {
    None,
    SetSwap(bool),
    SetPointer(CursorMode),
    /// The item of [`send_keys::items`] at this index for the host's platform.
    SendKeys(usize),
    SetLatched(LatchedModifier, bool),
    /// Sync clipboard switched to this: the session follows at once, and it is saved.
    SetClipboardSync(bool),
    ClipboardCancel,
    ClipboardAllowAccess,
    SetMediaInsideTailscale(bool),
    SetStatistics(bool),
    /// The settings this row's choice comes to, all of them.
    SetQuality(QualitySettings),
    /// A slider's own: its value arrives with the kit's signal, as `Command::Slide`.
    Slide(QualityField),
    /// Mute the session's sound, or not. The session's alone, never saved.
    SetMuted(bool),
    /// The volume slider's own: its value, in percent, arrives with the kit's signal, as
    /// `Command::Volume`.
    SlideVolume,
    /// Turn viewer-to-host microphone forwarding on or off. Session-local, never saved.
    SetMicEnabled(bool),
    /// Switch between Continuous (Toggle) and Hold to talk activation modes.
    SetMicMode(MicMode),
    /// Choose a local capture device by id (`None` selects the system default input).
    SelectMicDevice(Option<String>),
    /// Toggle client-side microphone noise suppression; applied immediately and persisted.
    SetMicNoiseSuppression(bool),
    /// Ask the host to show the display with this id.
    SelectDisplay(u8),
    /// The frame-rate cap the next sessions ask every host for; 0 is the display maximum.
    SetFrameRateCap(u8),
    /// The codec the next sessions ask every host for; None is Automatic.
    SetCodec(Option<VideoCodec>),
    SetScaleMode(ScaleMode),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuRow {
    pub id: String,
    pub title: String,
    /// What a screen reader says: the core's words, with the switch state.
    pub spoken: String,
    pub style: RowStyle,
    pub is_enabled: bool,
    pub closes_popover: bool,
    pub action: RowAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuSection {
    pub id: &'static str,
    pub heading: Option<String>,
    pub note: Option<String>,
    pub rows: Vec<MenuRow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardButton {
    pub action: CardAction,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardContent {
    pub title: Option<String>,
    pub sentence: Option<String>,
    pub buttons: Vec<CardButton>,
}

/// How the presenter's device is doing, which only the state card of a live session shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VideoHealth {
    #[default]
    Fine,
    /// The presenter asks for its device again.
    Retrying,
    GaveUp,
}

/// What the card needs besides the model.
pub struct CardContext<'a> {
    /// What the person named the host: the card's title says it.
    pub name: &'a str,
    pub elapsed_ms: u64,
    pub was_inside_tailscale: bool,
    /// What the core says of the session in its own words (`told`).
    pub reported: Option<String>,
    /// Whether this window can start the session again. A window the app's owner opened
    /// cannot: the terminal that asked for it decides.
    pub can_retry: bool,
    pub video: VideoHealth,
    /// What clearing the host's saved key came to, until the state changes: its words are
    /// the card's sentence and its buttons follow it.
    pub forgetting: Option<HostKeyForgetting>,
}

pub struct SessionModel {
    pub state: SessionState,
    pub path: Option<PathInfo>,
    pub input: Option<InputState>,
    pub features: Vec<String>,
    pub host_platform: Option<HostPlatform>,
    pub is_this_device: bool,
    pub is_swap_offered: bool,
    pub is_swap_on: bool,
    pub pointer_mode: CursorMode,
    pub scale_mode: ScaleMode,
    pub is_media_inside_tailscale: bool,
    pub is_showing_statistics: bool,
    /// Whether the session keeps both clipboards in step, as the core goes by it.
    pub is_clipboard_syncing: bool,
    /// The saved frame-rate cap, 0 for the display maximum.
    pub frame_rate_cap: u8,
    /// The saved codec, None for Automatic; a session asks for it only while
    /// `decodable_codecs` holds it.
    pub codec: Option<VideoCodec>,
    /// What the presenter decodes in hardware, bit (id − 1) for each codec.
    pub decodable_codecs: u32,
    /// The modifiers of this session's own shortcuts, as the core read them when it started;
    /// the hint names the release chord by them.
    pub shortcut_keys: ShortcutKeys,
    /// The last change to the viewer's settings could not be saved. Said in the popovers
    /// that hold a setting, until a later change is saved.
    pub is_settings_unsaved: bool,
    /// The last numbers the core sampled.
    pub stats: Option<SessionStats>,
    /// Where quality stands, as the core last said.
    pub quality: Option<QualityStatus>,
    /// What this window last asked for, which stands over `quality`'s `requested` while the
    /// core's reports of it are on their way.
    pub wanted: Option<QualitySettings>,
    /// The host's displays as the core last said, once it has said any.
    pub displays: Option<DisplayList>,
    pub clipboard: ClipboardProgress,
    pub has_clipboard_service: bool,
    pub is_fullscreen: bool,
    /// The window shows one application's window, which has no full screen.
    pub is_app_stream: bool,
    pub latched: BTreeSet<LatchedModifier>,
    /// Where the headed agent that drives the window stands; None while none does, and
    /// always in a build without the agent.
    pub agent: Option<AgentPill>,
    /// Where the session's sound stands, as the core last said (`audio_state`).
    pub audio: AudioState,
    /// The session's mute and volume (a gain from 0 to 1), as this window last set them:
    /// the session's alone, never saved.
    pub is_muted: bool,
    pub volume: f32,
    /// Where viewer-to-host microphone forwarding stands, as the core last reported.
    pub mic: MicUiState,
    /// Activation mode for this session (Continuous/Toggle vs Hold to talk).
    pub mic_mode: MicMode,
    /// Live atomic input meter level (`0.0..=1.0`).
    pub mic_level: f32,
    /// Local capture devices supplied by the shell for selection in the Microphone popover.
    pub mic_devices: Vec<MicInputDevice>,
    /// Selected local capture device id, or `None` for the system default input.
    pub selected_mic_device: Option<String>,
    /// Whether client-side microphone noise suppression is enabled for this session.
    pub mic_noise_suppression: bool,
    /// Persistent live-microphone indicator for the hidden-pill top-edge anchor chevron
    /// (renders a pulsing red dot whenever mic is ON).
    pub mic_active_indicator: bool,
}

impl Default for SessionModel {
    fn default() -> Self {
        SessionModel {
            state: SessionState::Connecting,
            path: None,
            input: None,
            features: Vec::new(),
            host_platform: None,
            is_this_device: false,
            is_swap_offered: false,
            is_swap_on: false,
            pointer_mode: CursorMode::Local,
            scale_mode: ScaleMode::Fit,
            is_media_inside_tailscale: false,
            is_showing_statistics: false,
            is_clipboard_syncing: false,
            frame_rate_cap: 0,
            codec: None,
            decodable_codecs: 0,
            shortcut_keys: ShortcutKeys::Standard,
            is_settings_unsaved: false,
            stats: None,
            quality: None,
            wanted: None,
            displays: None,
            clipboard: ClipboardProgress::default(),
            has_clipboard_service: false,
            is_fullscreen: false,
            is_app_stream: false,
            latched: BTreeSet::new(),
            agent: None,
            audio: AudioState::Unavailable,
            is_muted: false,
            volume: 1.0,
            mic: MicUiState::Unavailable,
            mic_mode: MicMode::Toggle,
            mic_level: 0.0,
            mic_devices: Vec::new(),
            selected_mic_device: None,
            mic_noise_suppression: rdx_devices::settings::DEFAULT_MIC_NOISE_SUPPRESSION,
            mic_active_indicator: false,
        }
    }
}

impl SessionModel {
    /// The clipboard control needs a clipboard of this computer and the host's feature.
    pub fn has_clipboard(&self) -> bool {
        self.has_clipboard_service && self.has_feature("clipboard")
    }

    /// The Sound control is offered while a session that settled `audio` can still play: an
    /// ended or failed session has no sound to control.
    pub fn has_sound(&self) -> bool {
        let is_over = matches!(
            self.state,
            SessionState::Failed { .. } | SessionState::Ended { .. }
        );
        !is_over && self.has_feature("audio")
    }

    /// The Microphone control is offered while a session settled `microphone` or holds any
    /// non-`Unavailable` mic state — explicitly keeping it visible with `MIC_HOST_DRIVER_MISSING`
    /// when the host reports `DriverMissing`.
    pub fn has_microphone(&self) -> bool {
        let is_over = matches!(
            self.state,
            SessionState::Failed { .. } | SessionState::Ended { .. }
        );
        !is_over && (self.has_feature("microphone") || self.mic != MicUiState::Unavailable)
    }

    /// Updates [`Self::mic`] and keeps [`Self::mic_active_indicator`] and [`Self::mic_level`]
    /// synchronized (indicator is true whenever mic is ON, including while the pill is hidden).
    pub fn set_mic_state(&mut self, state: MicUiState) {
        self.mic = state;
        self.mic_active_indicator = state == MicUiState::Active;
        if !matches!(state, MicUiState::Starting | MicUiState::Active) {
            self.mic_level = 0.0;
        }
    }

    /// Snapshot of the Microphone popover state for shells rendering custom mic popovers.
    pub fn mic_popover_state(&self) -> MicPopoverState {
        MicPopoverState {
            state: self.mic,
            is_active: self.mic == MicUiState::Active,
            mode: self.mic_mode,
            level: if self.mic_level.is_finite() {
                self.mic_level.clamp(0.0, 1.0)
            } else {
                0.0
            },
            devices: self.mic_devices.clone(),
            selected_device_id: self.selected_mic_device.clone(),
            noise_suppression: self.mic_noise_suppression,
            note: mic_note(self.mic),
        }
    }

    /// The host answered `cursor`, so it sends shapes and the pointer can be chosen.
    pub fn has_cursor(&self) -> bool {
        self.has_feature("cursor")
    }

    fn has_feature(&self, name: &str) -> bool {
        self.features.iter().any(|feature| feature == name)
    }

    /// What the keyboard does now, under the pill.
    pub fn hint(&self) -> Option<String> {
        self.input.and_then(|input| {
            pill_hint_for(
                input,
                self.is_this_device,
                self.shortcut_keys,
                crate::words::KEYBOARD,
            )
        })
    }

    /// What the quality controls show: what this window asked for, else what the core
    /// reported, else the defaults.
    pub fn settings(&self) -> QualitySettings {
        self.wanted
            .or_else(|| self.quality.map(|status| status.requested))
            .unwrap_or_default()
    }

    /// The statistics rows that have a number.
    pub fn stat_rows(&self) -> Vec<StatRow> {
        self.stats
            .map(stat_rows)
            .unwrap_or_default()
            .into_iter()
            .filter(|row| row.value != words::STAT_UNKNOWN)
            .collect()
    }

    pub fn pill_items(&self) -> Vec<PillItem> {
        // The core offers the Display control where the host lists two displays or more.
        pill_controls(
            self.has_clipboard(),
            self.has_sound(),
            self.displays.clone(),
            self.agent,
            self.has_microphone(),
        )
        .into_iter()
        .filter(|control| !(self.is_app_stream && *control == PillControl::Fullscreen))
        .filter_map(|control| self.item(control))
        .collect()
    }

    fn item(&self, control: PillControl) -> Option<PillItem> {
        let is_mic_live = self.mic == MicUiState::Active;
        let is_on = match control {
            PillControl::Fullscreen => self.is_fullscreen,
            PillControl::Microphone => is_mic_live,
            _ => false,
        };
        let spoken = pill_label(control, is_on).unwrap_or_default();
        let plain = |kind, glyph| PillItem {
            kind,
            glyph,
            text: None,
            spoken: spoken.clone(),
            is_amber: false,
            is_live: false,
        };
        Some(match control {
            PillControl::Path => {
                let word = self.path.as_ref().map(|path| path_word(path.word));
                PillItem {
                    kind: PillKind::Path,
                    glyph: GLYPH_DOT,
                    spoken: word
                        .as_deref()
                        .map_or_else(|| spoken.clone(), |word| words::path_label(&spoken, word)),
                    text: word,
                    is_amber: self
                        .path
                        .as_ref()
                        .is_some_and(|path| path.word == PathWord::Relayed),
                    is_live: false,
                }
            }
            PillControl::Quality => plain(PillKind::Quality, GLYPH_QUALITY),
            PillControl::Keyboard => plain(PillKind::Keyboard, GLYPH_KEYBOARD),
            PillControl::Clipboard => plain(PillKind::Clipboard, GLYPH_CLIPBOARD),
            PillControl::Display => plain(PillKind::Display, GLYPH_DISPLAY),
            PillControl::Fullscreen => plain(
                PillKind::Fullscreen,
                if self.is_fullscreen {
                    GLYPH_LEAVE_FULLSCREEN
                } else {
                    GLYPH_ENTER_FULLSCREEN
                },
            ),
            // One application's window says in words that its way out ends the stream.
            PillControl::Disconnect if self.is_app_stream => {
                let word = pill_end_stream_label();
                PillItem {
                    kind: PillKind::Disconnect,
                    glyph: GLYPH_DISCONNECT,
                    text: Some(word.clone()),
                    spoken: word,
                    is_amber: false,
                    is_live: false,
                }
            }
            PillControl::Disconnect => plain(PillKind::Disconnect, GLYPH_DISCONNECT),
            PillControl::Sound => plain(
                PillKind::Sound,
                if self.is_muted {
                    GLYPH_MUTED
                } else {
                    GLYPH_SOUND
                },
            ),
            PillControl::Microphone => PillItem {
                kind: PillKind::Microphone,
                glyph: if is_mic_live {
                    GLYPH_MIC
                } else {
                    GLYPH_MIC_OFF
                },
                text: None,
                spoken,
                is_amber: matches!(
                    self.mic,
                    MicUiState::DriverMissing | MicUiState::DriverError | MicUiState::Paused
                ),
                is_live: is_mic_live,
            },
            // The control shows the core's whole label: what the agent does, and the press.
            PillControl::Agent => {
                let is_controlling = self.agent == Some(AgentPill::Controlling);
                let spoken = pill_label(control, is_controlling).unwrap_or_default();
                PillItem {
                    kind: PillKind::Agent,
                    glyph: GLYPH_DOT,
                    text: Some(spoken.clone()),
                    spoken,
                    is_amber: is_controlling,
                    is_live: false,
                }
            }
        })
    }

    // The popovers.

    pub fn sections(&self, popover: Popover) -> Vec<MenuSection> {
        let mut sections = match popover {
            Popover::Path => self.path_sections(),
            Popover::Quality => self.quality_sections(),
            Popover::Keyboard => self.keyboard_sections(),
            Popover::Clipboard => return self.clipboard_sections(),
            // Mute and volume are the session's and never saved.
            Popover::Sound => return self.sound_sections(),
            Popover::Microphone => self.microphone_sections(),
            Popover::Display => {
                return self
                    .displays
                    .as_ref()
                    .map(displays::sections)
                    .unwrap_or_default()
            }
        };
        // The popovers that hold a setting say when the last change to one was not saved.
        if self.is_settings_unsaved {
            sections.push(MenuSection {
                id: "unsaved",
                heading: None,
                note: Some(words::SETTINGS_NOT_SAVED.to_owned()),
                rows: Vec::new(),
            });
        }
        sections
    }

    /// Mute, volume and the core's line for why nothing plays, as the macOS app's popover.
    fn sound_sections(&self) -> Vec<MenuSection> {
        let mute = MenuRow {
            id: "mute".to_owned(),
            title: words::MUTE.to_owned(),
            spoken: format!("{}, {}", words::MUTE, on_off(self.is_muted)),
            style: RowStyle::Toggle(self.is_muted),
            is_enabled: true,
            closes_popover: false,
            action: RowAction::SetMuted(!self.is_muted),
        };
        let percent = volume_percent(self.volume);
        let text = words::quality_percent(percent);
        let volume = MenuRow {
            id: "volume".to_owned(),
            title: words::VOLUME.to_owned(),
            spoken: format!("{}, {text}", words::VOLUME),
            style: RowStyle::Slider(SliderRow {
                min: 0,
                max: VOLUME_FULL_PERCENT,
                step: VOLUME_STEP_PERCENT,
                large_step: 2 * VOLUME_STEP_PERCENT,
                value: percent,
                text,
            }),
            is_enabled: true,
            closes_popover: false,
            action: RowAction::SlideVolume,
        };
        vec![MenuSection {
            id: "sound",
            heading: None,
            note: sound_note(self.audio),
            rows: vec![mute, volume],
        }]
    }

    /// Microphone on/off toggle, live input level meter, activation mode (Continuous vs Hold to
    /// talk), input device selector, and the core's GUI-safe status/setup note.
    fn microphone_sections(&self) -> Vec<MenuSection> {
        let is_on = matches!(self.mic, MicUiState::Starting | MicUiState::Active);
        let can_toggle = !matches!(
            self.mic,
            MicUiState::Unavailable
                | MicUiState::HostOff
                | MicUiState::DriverMissing
                | MicUiState::Disallowed
        );
        let toggle_row = MenuRow {
            id: "mic-toggle".to_owned(),
            title: words::MICROPHONE.to_owned(),
            spoken: format!("{}, {}", words::MICROPHONE, on_off(is_on)),
            style: RowStyle::Toggle(is_on),
            is_enabled: can_toggle,
            closes_popover: false,
            action: RowAction::SetMicEnabled(!is_on),
        };
        let level_percent = volume_percent(self.mic_level);
        let meter_row = MenuRow {
            id: "mic-level".to_owned(),
            title: if self.mic == MicUiState::Active {
                words::MIC_LIVE.to_owned()
            } else {
                words::MIC_OFF.to_owned()
            },
            spoken: format!(
                "{}, {}",
                words::MICROPHONE,
                words::quality_percent(level_percent)
            ),
            style: RowStyle::Meter(level_percent),
            is_enabled: is_on,
            closes_popover: false,
            action: RowAction::None,
        };
        let mut sections = vec![MenuSection {
            id: "microphone",
            heading: None,
            note: mic_note(self.mic),
            rows: vec![toggle_row, meter_row],
        }];

        let mode_rows = vec![
            radio(
                "mic-mode-continuous".to_owned(),
                words::MIC_CONTINUOUS.to_owned(),
                self.mic_mode == MicMode::Toggle,
            )(RowAction::SetMicMode(MicMode::Toggle)),
            radio(
                "mic-mode-ptt".to_owned(),
                words::MIC_HOLD_TO_TALK.to_owned(),
                self.mic_mode == MicMode::HoldToTalk,
            )(RowAction::SetMicMode(MicMode::HoldToTalk)),
        ];
        sections.push(MenuSection {
            id: "mic-mode",
            heading: Some(words::MIC_MODE.to_owned()),
            note: None,
            rows: mode_rows,
        });

        let mut device_rows = vec![radio(
            "mic-device-default".to_owned(),
            words::MIC_DEFAULT_INPUT.to_owned(),
            self.selected_mic_device.is_none(),
        )(RowAction::SelectMicDevice(None))];
        for device in &self.mic_devices {
            let selected = self.selected_mic_device.as_deref() == Some(device.id.as_str());
            device_rows.push(radio(
                format!("mic-device-{}", device.id),
                device.name.clone(),
                selected,
            )(RowAction::SelectMicDevice(Some(
                device.id.clone(),
            ))));
        }
        sections.push(MenuSection {
            id: "mic-device",
            heading: Some(words::MIC_INPUT_DEVICE.to_owned()),
            note: None,
            rows: device_rows,
        });
        sections.push(MenuSection {
            id: "mic-filter",
            heading: None,
            note: Some(words::MIC_NOISE_SUPPRESSION_NOTE.to_owned()),
            rows: vec![MenuRow {
                id: "mic-noise-suppression".to_owned(),
                title: words::MIC_NOISE_SUPPRESSION.to_owned(),
                spoken: format!(
                    "{}, {}",
                    words::MIC_NOISE_SUPPRESSION,
                    on_off(self.mic_noise_suppression)
                ),
                style: RowStyle::Toggle(self.mic_noise_suppression),
                is_enabled: true,
                closes_popover: false,
                action: RowAction::SetMicNoiseSuppression(!self.mic_noise_suppression),
            }],
        });
        sections
    }

    fn path_sections(&self) -> Vec<MenuSection> {
        let note = self
            .path
            .as_ref()
            .map(|path| path.sentence.clone())
            .filter(|sentence| !sentence.is_empty());
        vec![MenuSection {
            id: "path",
            heading: None,
            note,
            rows: vec![toggle(
                "inside",
                PillCommand::KeepMediaInsideTailscale,
                self.is_media_inside_tailscale,
                RowAction::SetMediaInsideTailscale(!self.is_media_inside_tailscale),
            )],
        }]
    }

    fn quality_sections(&self) -> Vec<MenuSection> {
        let settings = self.settings();
        let mut sections = host_quality_sections(
            settings,
            self.quality,
            self.has_feature("audio"),
            self.scale_slider(settings),
        );
        if !self.is_app_stream {
            let rows = ScaleMode::ALL
                .into_iter()
                .map(|mode| {
                    radio(
                        mode.id().to_owned(),
                        mode.label().to_owned(),
                        self.scale_mode == mode,
                    )(RowAction::SetScaleMode(mode))
                })
                .collect();
            sections.push(MenuSection {
                id: "scale-mode",
                heading: Some("View scale".to_owned()),
                note: None,
                rows,
            });
        }
        sections.push(MenuSection {
            id: "quality-view",
            heading: None,
            note: None,
            rows: vec![toggle(
                "statistics",
                PillCommand::ShowStatistics,
                self.is_showing_statistics,
                RowAction::SetStatistics(!self.is_showing_statistics),
            )],
        });
        sections.extend(self.next_session_sections());
        sections
    }

    /// The viewer's frame-rate cap and codec, which the next sessions ask every host for:
    /// the macOS app's Settings choices, with its words. Only the codecs the presenter
    /// decodes are listed, and a saved one it does not decode shows as Automatic.
    fn next_session_sections(&self) -> [MenuSection; 2] {
        let caps = frame_rate_caps().into_iter().map(|cap| {
            let id = format!("frame-rate-{cap}");
            let row = radio(id, frame_rate_cap_label(cap), cap == self.frame_rate_cap);
            row(RowAction::SetFrameRateCap(cap))
        });
        let asked = decodable_codec(self.codec, self.decodable_codecs);
        let codecs = codec_choices(self.decodable_codecs)
            .into_iter()
            .map(|codec| {
                let id = format!("codec-{}", codec.map_or("automatic", VideoCodec::name));
                radio(id, codec_label(codec), codec == asked)(RowAction::SetCodec(codec))
            });
        [
            MenuSection {
                id: "next-session-frame-rate",
                heading: Some(words::FRAME_RATE_CAP.to_owned()),
                note: Some(words::FRAME_RATE_CAP_NOTE.to_owned()),
                rows: caps.collect(),
            },
            MenuSection {
                id: "next-session-codec",
                heading: Some(words::CODEC.to_owned()),
                note: Some(codec_note(self.codec, self.decodable_codecs)),
                rows: codecs.collect(),
            },
        ]
    }

    /// The resolution slider: from the host's floor to the window's fit, in whole steps.
    fn scale_slider(&self, settings: QualitySettings) -> SliderRow {
        let status = self.quality;
        let ceil_step = |percent: u32| percent.div_ceil(SCALE_STEP_PERCENT) * SCALE_STEP_PERCENT;
        let long_edge = status
            .and_then(|status| Some(status.native_width?.max(status.native_height?)))
            .filter(|edge| *edge > 0);
        let min = long_edge.map_or(SCALE_LOWEST_PERCENT, |edge| {
            ceil_step((HOST_FLOOR_PIXELS * 100).div_ceil(edge)).clamp(SCALE_LOWEST_PERCENT, 95)
        });
        let top = status
            .and_then(|status| status.fit_permille)
            .map_or(100, |fit| u32::from(fit) / 50 * SCALE_STEP_PERCENT);
        let max = top.clamp(min + SCALE_STEP_PERCENT, 100);
        let permille = u32::from(settings.scale_permille);
        let value = ((permille + 25) / 50 * SCALE_STEP_PERCENT).clamp(min, max);
        SliderRow {
            min,
            max,
            step: SCALE_STEP_PERCENT,
            large_step: 2 * SCALE_STEP_PERCENT,
            value,
            text: words::quality_percent((permille + 5) / 10),
        }
    }

    fn keyboard_sections(&self) -> Vec<MenuSection> {
        let mut sections = vec![self.basics_section(), self.latch_section()];
        let keys: Vec<MenuRow> = send_keys::items(self.host_kind())
            .into_iter()
            .enumerate()
            .map(|(index, item)| MenuRow {
                id: format!("keys-{}", item.title),
                title: item.title.to_owned(),
                spoken: item.title.to_owned(),
                style: RowStyle::Button,
                is_enabled: true,
                closes_popover: true,
                action: RowAction::SendKeys(index),
            })
            .collect();
        if !keys.is_empty() {
            sections.push(MenuSection {
                id: "keys",
                heading: None,
                note: None,
                rows: keys,
            });
        }
        sections
    }

    pub fn host_kind(&self) -> Option<HostKind> {
        self.host_platform.map(|platform| match platform {
            HostPlatform::Macos => HostKind::Macos,
            HostPlatform::Windows => HostKind::Windows,
            HostPlatform::Linux => HostKind::Linux,
        })
    }

    /// The swap where the session offers it, and who draws the cursor.
    fn basics_section(&self) -> MenuSection {
        let mut rows = Vec::new();
        if self.is_swap_offered {
            rows.push(toggle(
                "swap",
                PillCommand::ModifierSwap,
                self.is_swap_on,
                RowAction::SetSwap(!self.is_swap_on),
            ));
        }
        if !self.has_cursor() {
            return MenuSection {
                id: "basics",
                heading: None,
                note: Some(words::HOST_DRAWS_ITS_OWN_CURSOR.to_owned()),
                rows,
            };
        }
        rows.push(self.pointer_row("local", PillCommand::LocalPointer, CursorMode::Local));
        rows.push(self.pointer_row("remote", PillCommand::RemotePointer, CursorMode::Remote));
        MenuSection {
            id: "basics",
            heading: None,
            note: None,
            rows,
        }
    }

    fn pointer_row(&self, id: &str, command: PillCommand, mode: CursorMode) -> MenuRow {
        let is_on = mode == self.pointer_mode;
        let spoken = pill_command_label(command, is_on);
        MenuRow {
            id: id.to_owned(),
            title: words::visible_text(&spoken).to_owned(),
            spoken,
            style: RowStyle::Radio(is_on),
            is_enabled: true,
            closes_popover: false,
            action: RowAction::SetPointer(mode),
        }
    }

    /// Modifiers held for the next key typed, under the Send Keys heading.
    fn latch_section(&self) -> MenuSection {
        let rows = LatchedModifier::ALL
            .into_iter()
            .map(|modifier| {
                let is_on = self.latched.contains(&modifier);
                let title = words::modifier(modifier);
                MenuRow {
                    id: format!("latch-{title}"),
                    title: title.to_owned(),
                    spoken: format!("{title}, {}", on_off(is_on)),
                    style: RowStyle::Toggle(is_on),
                    is_enabled: true,
                    closes_popover: false,
                    action: RowAction::SetLatched(modifier, !is_on),
                }
            })
            .collect();
        MenuSection {
            id: "latch",
            heading: Some(pill_command_label(PillCommand::SendKeys, false)),
            note: Some(words::LATCHED_MODIFIERS_HEADING.to_owned()),
            rows,
        }
    }

    fn clipboard_sections(&self) -> Vec<MenuSection> {
        let is_running = self.clipboard.is_running();
        let mut rows = vec![toggle(
            "sync",
            PillCommand::SyncClipboard,
            self.is_clipboard_syncing,
            RowAction::SetClipboardSync(!self.is_clipboard_syncing),
        )];
        if is_running {
            rows.push(button(
                "cancel",
                PillCommand::CancelClipboard,
                true,
                RowAction::ClipboardCancel,
            ));
        }
        if self.clipboard.needs_access() && !is_running {
            rows.push(button(
                "access",
                PillCommand::AllowClipboardAccess,
                true,
                RowAction::ClipboardAllowAccess,
            ));
        }
        vec![MenuSection {
            id: "clipboard",
            heading: None,
            note: self
                .clipboard
                .outcome()
                .map(|o| clipboard_outcome(o.status, o.direction)),
            rows,
        }]
    }

    // The state card.

    pub fn card(&self, context: &CardContext<'_>) -> Option<CardContent> {
        let name = context.name.to_owned();
        if matches!(self.state, SessionState::Presenting) {
            match context.video {
                VideoHealth::Fine => {}
                VideoHealth::Retrying => {
                    return Some(CardContent {
                        title: Some(words::VIDEO_RETRYING.to_owned()),
                        sentence: None,
                        buttons: Vec::new(),
                    })
                }
                VideoHealth::GaveUp => {
                    return Some(CardContent {
                        title: Some(words::VIDEO_STOPPED.to_owned()),
                        sentence: None,
                        buttons: vec![card_button(CardAction::Close)],
                    })
                }
            }
        }
        let title = card_title(self.state, name.clone());
        // What clearing the host's saved key came to says itself, and its buttons follow it.
        let (reported, actions) = match &context.forgetting {
            Some(forgetting) => {
                let (HostKeyForgetting::Cleared { told } | HostKeyForgetting::NotCleared { told }) =
                    forgetting;
                let actions = forgetting_card_actions(forgetting.clone());
                (Some(told.clone()), actions)
            }
            None => (context.reported.clone(), card_actions(self.state)),
        };
        let sentence = card_sentence(
            self.state,
            context.elapsed_ms,
            context.was_inside_tailscale,
            reported,
            name,
        );
        // Clearing a host's saved key leads to joining it again, so a window that cannot
        // start its session again offers neither.
        let starts_again = |action: &CardAction| {
            matches!(action, CardAction::TryAgain | CardAction::ForgetHostKey)
        };
        let buttons: Vec<CardButton> = actions
            .into_iter()
            .filter(|action| context.can_retry || !starts_again(action))
            .map(card_button)
            .collect();
        if title.is_none() && sentence.is_none() && buttons.is_empty() {
            return None;
        }
        Some(CardContent {
            title,
            sentence,
            buttons,
        })
    }
}

/// The state of a switch, said beside its name to a screen reader.
pub(super) fn on_off(is_on: bool) -> &'static str {
    if is_on {
        words::QUALITY_ON
    } else {
        words::QUALITY_OFF
    }
}

pub fn host_quality_sections(
    settings: QualitySettings,
    quality: Option<QualityStatus>,
    has_sound: bool,
    scale: SliderRow,
) -> Vec<MenuSection> {
    let availability = quality.map_or(QualityAvailability::Unknown, |status| status.availability);
    let is_enabled = availability != QualityAvailability::HostUnsupported;
    let mut sections = vec![
        MenuSection {
            id: "quality-mode",
            heading: None,
            note: (!is_enabled).then(|| words::HOST_UNSUPPORTED.to_owned()),
            rows: [
                ("auto", QualityMode::Auto, words::MODE_AUTO),
                ("manual", QualityMode::Manual, words::MODE_MANUAL),
            ]
            .into_iter()
            .map(|(id, mode, title)| {
                let is_on = settings.mode == mode;
                MenuRow {
                    id: id.to_owned(),
                    title: title.to_owned(),
                    spoken: format!("{title}, {}", on_off(is_on)),
                    style: RowStyle::Radio(is_on),
                    is_enabled,
                    closes_popover: false,
                    action: RowAction::SetQuality(QualitySettings { mode, ..settings }),
                }
            })
            .collect(),
        },
        MenuSection {
            id: "quality-limits",
            heading: None,
            note: None,
            rows: vec![
                slider_row(
                    "scale",
                    words::QUALITY_RESOLUTION,
                    QualityField::Scale,
                    scale,
                    is_enabled,
                ),
                slider_row(
                    "priority",
                    words::QUALITY_PRIORITY,
                    QualityField::Priority,
                    priority_slider(settings),
                    is_enabled,
                ),
                slider_row(
                    "fps",
                    words::QUALITY_FRAME_RATE,
                    QualityField::MaxFps,
                    fps_slider(settings),
                    is_enabled,
                ),
                slider_row(
                    "bitrate",
                    words::QUALITY_BITRATE,
                    QualityField::MaxBitrate,
                    bitrate_slider(settings),
                    is_enabled,
                ),
            ],
        },
        MenuSection {
            id: "quality-presets",
            heading: None,
            note: None,
            rows: [
                (
                    "sharp-text",
                    QualityPreset::SharpText,
                    words::PRESET_SHARP_TEXT,
                ),
                (
                    "smooth-motion",
                    QualityPreset::SmoothMotion,
                    words::PRESET_SMOOTH_MOTION,
                ),
                (
                    "low-bandwidth",
                    QualityPreset::LowBandwidth,
                    words::PRESET_LOW_BANDWIDTH,
                ),
            ]
            .into_iter()
            .map(|(id, preset, title)| MenuRow {
                id: id.to_owned(),
                title: title.to_owned(),
                spoken: title.to_owned(),
                style: RowStyle::Button,
                is_enabled,
                closes_popover: false,
                action: RowAction::SetQuality(QualitySettings {
                    filter: settings.filter,
                    ..QualitySettings::preset(preset)
                }),
            })
            .collect(),
        },
    ];
    if has_sound {
        let is_reduced =
            quality.is_some_and(|status| status.sound_point == Some(SoundPoint::Reduced));
        sections.push(MenuSection {
            id: "quality-sound",
            heading: None,
            note: is_reduced.then(|| words::SOUND_REDUCED.to_owned()),
            rows: vec![MenuRow {
                id: "reduce-sound".to_owned(),
                title: words::REDUCE_SOUND.to_owned(),
                spoken: format!("{}, {}", words::REDUCE_SOUND, on_off(settings.reduce_audio)),
                style: RowStyle::Toggle(settings.reduce_audio),
                is_enabled,
                closes_popover: false,
                action: RowAction::SetQuality(QualitySettings {
                    reduce_audio: !settings.reduce_audio,
                    ..settings
                }),
            }],
        });
    }
    sections
}

fn slider_row(
    id: &str,
    title: &str,
    field: QualityField,
    slider: SliderRow,
    is_enabled: bool,
) -> MenuRow {
    MenuRow {
        id: id.to_owned(),
        title: title.to_owned(),
        spoken: format!("{title}, {}", slider.text),
        style: RowStyle::Slider(slider),
        is_enabled,
        closes_popover: false,
        action: RowAction::Slide(field),
    }
}

fn priority_slider(settings: QualitySettings) -> SliderRow {
    let priority = settings.priority.min(PRIORITY_STOPS);
    let text = match priority {
        0 => words::PRIORITY_PERFORMANCE,
        1 => words::PRIORITY_LEANING_PERFORMANCE,
        2 => words::PRIORITY_BALANCED,
        3 => words::PRIORITY_LEANING_QUALITY,
        _ => words::PRIORITY_QUALITY,
    };
    SliderRow {
        min: 0,
        max: u32::from(PRIORITY_STOPS),
        step: 1,
        large_step: 1,
        value: u32::from(priority),
        text: text.to_owned(),
    }
}

/// A limit slider over its stops: it stands at the nearest and says the real value.
fn stops_slider(stop_count: usize, nearest: u32, text: String) -> SliderRow {
    SliderRow {
        min: 0,
        max: u32::try_from(stop_count - 1).unwrap_or(0),
        step: 1,
        large_step: 1,
        value: nearest,
        text,
    }
}

fn fps_slider(settings: QualitySettings) -> SliderRow {
    let text = if settings.max_fps == 0 {
        words::QUALITY_NO_LIMIT.to_owned()
    } else {
        words::quality_fps(u32::from(settings.max_fps))
    };
    stops_slider(
        FPS_STOPS.len(),
        nearest_stop(&FPS_STOPS, u32::from(settings.max_fps)),
        text,
    )
}

fn bitrate_slider(settings: QualitySettings) -> SliderRow {
    let kbps = settings.max_bitrate_kbps;
    let text = if kbps == 0 {
        words::QUALITY_NO_LIMIT.to_owned()
    } else {
        words::quality_mbps(kbps)
    };
    stops_slider(
        BITRATE_STOPS_KBPS.len(),
        nearest_stop(&BITRATE_STOPS_KBPS, kbps),
        text,
    )
}

/// What the poor-connection toast says and offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastText {
    pub message: String,
    /// The notice's action, then not showing notices again for this host.
    pub actions: Vec<String>,
}

/// What one of the toast's actions does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastChoice {
    SwitchToAuto,
    OpenSettings,
    DontShowForHost,
}

pub fn toast_text(notice: QualityNotice) -> Option<ToastText> {
    let message = notice_sentence(notice.reason)?;
    let action = match notice.action {
        NoticeAction::SwitchToAuto => words::SWITCH_TO_AUTO,
        NoticeAction::OpenQualitySettings => words::OPEN_QUALITY_SETTINGS,
    };
    Some(ToastText {
        message,
        actions: vec![
            action.to_owned(),
            words::DONT_SHOW_AGAIN_FOR_THIS_HOST.to_owned(),
        ],
    })
}

/// The action at `index` of [`toast_text`]'s.
pub fn toast_choice(notice: QualityNotice, index: usize) -> Option<ToastChoice> {
    match index {
        0 => Some(match notice.action {
            NoticeAction::SwitchToAuto => ToastChoice::SwitchToAuto,
            NoticeAction::OpenQualitySettings => ToastChoice::OpenSettings,
        }),
        1 => Some(ToastChoice::DontShowForHost),
        _ => None,
    }
}

/// `settings` in auto, everything else kept.
pub fn switch_to_auto(settings: QualitySettings) -> QualitySettings {
    QualitySettings {
        mode: QualityMode::Auto,
        ..settings
    }
}

fn card_button(action: CardAction) -> CardButton {
    CardButton {
        action,
        title: card_button_title(action),
    }
}

/// A row of a choice of several, which `action` makes.
fn radio(id: String, title: String, is_on: bool) -> impl FnOnce(RowAction) -> MenuRow {
    move |action| MenuRow {
        spoken: format!("{title}, {}", on_off(is_on)),
        id,
        title,
        style: RowStyle::Radio(is_on),
        is_enabled: true,
        closes_popover: false,
        action,
    }
}

/// A switch the core words with its state: the box shows the state, the screen reader
/// hears it in the words.
fn toggle(id: &str, command: PillCommand, is_on: bool, action: RowAction) -> MenuRow {
    let spoken = pill_command_label(command, is_on);
    MenuRow {
        id: id.to_owned(),
        title: words::visible_text(&spoken).to_owned(),
        spoken,
        style: RowStyle::Toggle(is_on),
        is_enabled: true,
        closes_popover: false,
        action,
    }
}

fn button(id: &str, command: PillCommand, is_enabled: bool, action: RowAction) -> MenuRow {
    let spoken = pill_command_label(command, false);
    MenuRow {
        id: id.to_owned(),
        title: spoken.clone(),
        spoken,
        style: RowStyle::Button,
        is_enabled,
        closes_popover: false,
        action,
    }
}

/// A status of the host's, with nothing but its availability and what was asked for: for the
/// tests of this crate and of the shells, which draw what the model makes of it.
#[doc(hidden)]
pub fn status(availability: QualityAvailability, requested: QualitySettings) -> QualityStatus {
    QualityStatus {
        availability,
        pending: false,
        requested,
        native_width: None,
        native_height: None,
        capture_width: None,
        capture_height: None,
        fit_permille: None,
        fps_cap: None,
        max_qp: None,
        target_bitrate_kbps: None,
        ceiling_kbps: None,
        clamped: rdx_viewer_core::facade::QualityClamped::default(),
        condition: None,
        last_change: None,
        last_reason: None,
        last_change_age_ms: None,
        live: rdx_viewer_core::facade::QualityLive::default(),
        sound_point: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_viewer_core::facade::{
        AttemptReason, ClipboardEvent, ClipboardStatus, EndedReason, FailReason, QualityCondition,
        QualityFilter, SoundPoint,
    };

    use rdx_input::quality;

    use crate::clipboard::Direction;

    fn rows(model: &SessionModel, popover: Popover) -> Vec<MenuRow> {
        model
            .sections(popover)
            .into_iter()
            .flat_map(|section| section.rows)
            .collect()
    }

    fn row(model: &SessionModel, popover: Popover, id: &str) -> Option<MenuRow> {
        rows(model, popover).into_iter().find(|row| row.id == id)
    }

    /// The quality popover holds the macOS app's next-session choices with its words: every
    /// frame-rate cap, and only the codecs the presenter decodes, the one a session asks for
    /// marked. A saved codec the presenter does not decode is asked for, and marked, as
    /// Automatic; a row's choice is the change it saves.
    #[test]
    fn the_quality_popover_offers_the_frame_rate_caps_and_only_decodable_codecs() {
        let model = SessionModel {
            frame_rate_cap: 60,
            codec: Some(VideoCodec::Av1),
            decodable_codecs: 0b011,
            ..SessionModel::default()
        };
        let sections = model.sections(Popover::Quality);
        let titles = |id: &str| -> Vec<(String, RowStyle)> {
            let section = sections.iter().find(|section| section.id == id).unwrap();
            section
                .rows
                .iter()
                .map(|row| (row.title.clone(), row.style.clone()))
                .collect()
        };
        let on = |title: &str, is_on: bool| (title.to_owned(), RowStyle::Radio(is_on));
        assert_eq!(
            titles("next-session-frame-rate"),
            [
                on("Display maximum", false),
                on("30 fps", false),
                on("60 fps", true),
                on("120 fps", false),
                on("144 fps", false),
                on("240 fps", false),
            ]
        );
        assert_eq!(
            titles("next-session-codec"),
            [on("Automatic", true), on("HEVC", false), on("H.264", false)]
        );
        assert_eq!(
            row(&model, Popover::Quality, "codec-hevc").unwrap().action,
            RowAction::SetCodec(Some(VideoCodec::Hevc))
        );
        assert_eq!(
            row(&model, Popover::Quality, "frame-rate-0")
                .unwrap()
                .action,
            RowAction::SetFrameRateCap(0)
        );
        let h264_only = SessionModel {
            decodable_codecs: 0b001,
            ..model
        };
        assert!(row(&h264_only, Popover::Quality, "codec-hevc").is_none());
    }

    fn context(name: &str) -> CardContext<'_> {
        CardContext {
            name,
            elapsed_ms: 0,
            was_inside_tailscale: false,
            reported: None,
            can_retry: true,
            video: VideoHealth::Fine,
            forgetting: None,
        }
    }

    fn card(state: SessionState, context: CardContext<'_>) -> Option<CardContent> {
        let model = SessionModel {
            state,
            ..SessionModel::default()
        };
        model.card(&context)
    }

    fn actions(card: &CardContent) -> Vec<CardAction> {
        card.buttons.iter().map(|button| button.action).collect()
    }

    /// The headed agent's control leads the pill while an agent drives the window, and says
    /// what the agent does and the press that undoes it in the core's words, which it also
    /// shows; it opens nothing, and the owner's press is its own command.
    #[test]
    fn the_agent_control_leads_the_pill_only_while_an_agent_drives_the_window() {
        let mut model = SessionModel::default();
        let has_agent = |model: &SessionModel| {
            model
                .pill_items()
                .iter()
                .any(|item| item.kind == PillKind::Agent)
        };
        assert!(!has_agent(&model));
        model.agent = Some(AgentPill::Controlling);
        let first = model.pill_items().remove(0);
        assert_eq!(first.kind, PillKind::Agent);
        assert_eq!(first.spoken, "Agent controlling, Stop");
        assert_eq!(first.text.as_deref(), Some("Agent controlling, Stop"));
        assert!(first.is_amber);
        model.agent = Some(AgentPill::Paused);
        let first = model.pill_items().remove(0);
        assert_eq!(first.kind, PillKind::Agent);
        assert_eq!(first.text.as_deref(), Some("Paused, Resume"));
        assert!(!first.is_amber);
        assert_eq!(PillKind::Agent.popover(), None);
    }

    #[test]
    fn the_path_control_shows_only_its_word_and_speaks_it_with_the_label() {
        let mut model = SessionModel::default();
        let path = |model: &SessionModel| {
            model
                .pill_items()
                .into_iter()
                .find(|item| item.kind == PillKind::Path)
                .unwrap()
        };
        assert_eq!(path(&model).text, None, "no attempt has a path yet");
        assert!(!path(&model).is_amber);

        model.path = Some(PathInfo {
            word: PathWord::Relayed,
            sentence: "A sentence.".to_owned(),
        });
        let relayed = path(&model);
        assert_eq!(relayed.text.as_deref(), Some("Relayed"));
        assert!(relayed.is_amber);
        assert_eq!(
            relayed.spoken,
            format!("{}, Relayed", pill_label(PillControl::Path, false).unwrap())
        );
        assert_eq!(
            model.sections(Popover::Path)[0].note.as_deref(),
            Some("A sentence.")
        );
        model.path = Some(PathInfo {
            word: PathWord::Local,
            sentence: String::new(),
        });
        assert!(!path(&model).is_amber);
    }

    #[test]
    fn the_buttons_are_the_cores_in_its_order_and_fullscreen_says_which_way_it_goes() {
        let mut model = SessionModel::default();
        let kinds = |model: &SessionModel| -> Vec<PillKind> {
            model.pill_items().iter().map(|item| item.kind).collect()
        };
        assert_eq!(
            kinds(&model),
            [
                PillKind::Path,
                PillKind::Quality,
                PillKind::Keyboard,
                PillKind::Fullscreen,
                PillKind::Disconnect
            ]
        );
        let fullscreen = |model: &SessionModel| {
            model
                .pill_items()
                .into_iter()
                .find(|item| item.kind == PillKind::Fullscreen)
                .unwrap()
        };
        let before = fullscreen(&model);
        assert_eq!(
            before.spoken,
            pill_label(PillControl::Fullscreen, false).unwrap()
        );
        model.is_fullscreen = true;
        let after = fullscreen(&model);
        assert_eq!(
            after.spoken,
            pill_label(PillControl::Fullscreen, true).unwrap()
        );
        assert_ne!(before.spoken, after.spoken);
        assert_ne!(before.glyph, after.glyph);
    }

    /// One application's window has no full screen, so its pill offers none, and its way
    /// out says in words that it ends the stream; a desktop's stays the icon it was.
    #[test]
    fn the_pill_of_one_apps_window_offers_no_fullscreen_and_says_end_stream() {
        let model = SessionModel {
            is_app_stream: true,
            ..SessionModel::default()
        };
        let kinds: Vec<PillKind> = model.pill_items().iter().map(|item| item.kind).collect();
        assert_eq!(
            kinds,
            [
                PillKind::Path,
                PillKind::Quality,
                PillKind::Keyboard,
                PillKind::Disconnect
            ]
        );
        let way_out = |model: &SessionModel| {
            model
                .pill_items()
                .into_iter()
                .find(|item| item.kind == PillKind::Disconnect)
                .unwrap()
        };
        let end = way_out(&model);
        assert_eq!(end.text.as_deref(), Some("End stream"));
        assert_eq!(end.spoken, "End stream");
        let desktop = way_out(&SessionModel::default());
        assert_eq!(desktop.text, None);
        assert_eq!(desktop.spoken, "Disconnect");
    }

    #[test]
    fn the_clipboard_control_needs_the_hosts_feature_and_a_clipboard_of_this_computer() {
        let mut model = SessionModel::default();
        let has_control = |model: &SessionModel| {
            model
                .pill_items()
                .iter()
                .any(|item| item.kind == PillKind::Clipboard)
        };
        model.features = vec!["input".into(), "clipboard".into()];
        assert!(!has_control(&model), "this computer offered none");
        model.has_clipboard_service = true;
        assert!(has_control(&model));
        model.features = vec!["input".into()];
        assert!(!has_control(&model), "the host did not answer clipboard");
    }

    #[test]
    fn the_swap_row_is_offered_only_where_the_session_offers_it() {
        let mut model = SessionModel::default();
        assert!(row(&model, Popover::Keyboard, "swap").is_none());
        model.is_swap_offered = true;
        let swap = row(&model, Popover::Keyboard, "swap").unwrap();
        assert_eq!(
            swap.style,
            RowStyle::Toggle(false),
            "modifiers pass through until it is chosen"
        );
        assert_eq!(
            swap.action,
            RowAction::SetSwap(true),
            "choosing it turns it on"
        );
        assert_eq!(
            swap.spoken,
            pill_command_label(PillCommand::ModifierSwap, false)
        );
        assert_eq!(
            swap.title, "Swap Control and Command",
            "the state is the box's"
        );
    }

    #[test]
    fn pointer_choices_need_the_hosts_cursor_feature_and_otherwise_say_who_draws_it() {
        let mut model = SessionModel::default();
        assert!(row(&model, Popover::Keyboard, "local").is_none());
        assert_eq!(
            model.sections(Popover::Keyboard)[0].note.as_deref(),
            Some("This host draws its own cursor")
        );
        model.features = vec!["cursor".into()];
        model.pointer_mode = CursorMode::Remote;
        let local = row(&model, Popover::Keyboard, "local").unwrap();
        let remote = row(&model, Popover::Keyboard, "remote").unwrap();
        assert_eq!(local.style, RowStyle::Radio(false));
        assert_eq!(remote.style, RowStyle::Radio(true));
        assert_eq!(local.action, RowAction::SetPointer(CursorMode::Local));
        assert_eq!(remote.action, RowAction::SetPointer(CursorMode::Remote));
        assert_eq!(model.sections(Popover::Keyboard)[0].note, None);
    }

    #[test]
    fn send_keys_list_the_hosts_keys_once_the_host_is_known_and_latches_stand_above_them() {
        let mut model = SessionModel::default();
        let key_ids = |model: &SessionModel| -> Vec<String> {
            rows(model, Popover::Keyboard)
                .into_iter()
                .filter(|row| row.id.starts_with("keys-"))
                .map(|row| row.id)
                .collect()
        };
        assert!(key_ids(&model).is_empty());
        model.host_platform = Some(HostPlatform::Windows);
        let windows = key_ids(&model);
        assert!(!windows.is_empty());
        model.host_platform = Some(HostPlatform::Macos);
        assert_ne!(key_ids(&model), windows);

        let sections = model.sections(Popover::Keyboard);
        let latch = sections
            .iter()
            .find(|section| section.id == "latch")
            .unwrap();
        assert_eq!(latch.heading.as_deref(), Some("Send Keys"));
        assert_eq!(latch.note.as_deref(), Some("Hold for the next key"));
        assert_eq!(latch.rows.len(), LatchedModifier::ALL.len());
        model.latched.insert(LatchedModifier::Control);
        let control = row(&model, Popover::Keyboard, "latch-Control").unwrap();
        assert_eq!(control.style, RowStyle::Toggle(true));
        assert_eq!(
            control.action,
            RowAction::SetLatched(LatchedModifier::Control, false)
        );
        let tab = rows(&model, Popover::Keyboard)
            .into_iter()
            .find(|row| row.id == "keys-⌘Tab")
            .unwrap();
        assert!(tab.closes_popover, "a key sent closes the popover");
        let index = send_keys::items(Some(HostKind::Macos))
            .iter()
            .position(|item| item.title == "⌘Tab")
            .unwrap();
        assert_eq!(tab.action, RowAction::SendKeys(index));
    }

    #[test]
    fn a_clipboard_action_under_way_offers_cancel_and_missing_access_offers_to_allow_it() {
        let mut model = SessionModel::default();
        let enabled =
            |model: &SessionModel, id| row(model, Popover::Clipboard, id).map(|r| r.is_enabled);
        assert_eq!(enabled(&model, "sync"), Some(true));
        assert_eq!(enabled(&model, "cancel"), None);
        assert_eq!(enabled(&model, "access"), None);

        model.clipboard.apply(ClipboardEvent::Started {
            direction: Direction::Send,
            operation: 0,
        });
        assert_eq!(enabled(&model, "cancel"), Some(true));

        model.clipboard.apply(ClipboardEvent::Ended {
            direction: Direction::Send,
            status: ClipboardStatus::SetupRequired,
            bytes: 0,
            operation: 0,
        });
        assert_eq!(enabled(&model, "cancel"), None);
        assert_eq!(enabled(&model, "access"), Some(true));
        assert_eq!(
            model.sections(Popover::Clipboard)[0].note.as_deref(),
            Some("Clipboard access is needed first.")
        );
    }

    /// The clipboard menu holds one switch in place of Send and Copy: it shows whether the
    /// session syncs, and choosing it asks for the other state.
    #[test]
    fn the_clipboard_menu_is_one_sync_switch_that_asks_for_the_other_state() {
        let mut model = SessionModel::default();
        assert!(row(&model, Popover::Clipboard, "send").is_none());
        assert!(row(&model, Popover::Clipboard, "receive").is_none());
        for is_on in [false, true] {
            model.is_clipboard_syncing = is_on;
            let sync = row(&model, Popover::Clipboard, "sync").unwrap();
            assert_eq!(sync.style, RowStyle::Toggle(is_on));
            assert_eq!(
                sync.spoken,
                pill_command_label(PillCommand::SyncClipboard, is_on)
            );
            assert_eq!(sync.action, RowAction::SetClipboardSync(!is_on));
        }
    }

    fn with_quality(requested: QualitySettings) -> SessionModel {
        SessionModel {
            quality: Some(status(QualityAvailability::Available, requested)),
            ..SessionModel::default()
        }
    }

    fn slider(model: &SessionModel, id: &str) -> SliderRow {
        match row(model, Popover::Quality, id).map(|row| row.style) {
            Some(RowStyle::Slider(slider)) => slider,
            other => panic!("{id} is no slider: {other:?}"),
        }
    }

    /// Settings as auto leaves them, which the built-in default (manual) is not.
    fn auto_settings() -> QualitySettings {
        QualitySettings {
            mode: QualityMode::Auto,
            reduce_audio: true,
            ..QualitySettings::default()
        }
    }

    #[test]
    fn the_quality_popover_offers_the_modes_the_limits_the_presets_and_statistics_and_no_filter() {
        let model = with_quality(auto_settings());
        let ids: Vec<String> = rows(&model, Popover::Quality)
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(
            ids,
            [
                "auto",
                "manual",
                "scale",
                "priority",
                "fps",
                "bitrate",
                "sharp-text",
                "smooth-motion",
                "low-bandwidth",
                "scale-mode-fit",
                "scale-mode-actual",
                "scale-mode-fill",
                "statistics",
                "frame-rate-0",
                "frame-rate-30",
                "frame-rate-60",
                "frame-rate-120",
                "frame-rate-144",
                "frame-rate-240",
                "codec-automatic",
                "codec-h264"
            ],
            "this shell's presenter has no filter, and no audio was settled; the next \
             sessions' frame-rate cap and codec follow the other controls"
        );
        let auto = row(&model, Popover::Quality, "auto").unwrap();
        let manual = row(&model, Popover::Quality, "manual").unwrap();
        assert_eq!(auto.style, RowStyle::Radio(true));
        assert_eq!(manual.style, RowStyle::Radio(false));
        assert_eq!(auto.title, "Auto");
        assert_eq!(manual.title, "Manual");
        assert!(rows(&model, Popover::Quality)
            .iter()
            .all(|row| row.is_enabled));
        let mut model = model;
        model.is_showing_statistics = true;
        let statistics = row(&model, Popover::Quality, "statistics").unwrap();
        assert_eq!(statistics.style, RowStyle::Toggle(true));
        assert_eq!(statistics.action, RowAction::SetStatistics(false));
        let inside = row(&model, Popover::Path, "inside").unwrap();
        assert_eq!(inside.action, RowAction::SetMediaInsideTailscale(true));
    }

    /// Toward a host that did not answer `quality` nothing is sent: the controls stand
    /// disabled, and the first says why. Statistics and the next sessions' frame-rate cap and
    /// codec are the viewer's own, so they stay enabled. Before the host has
    /// answered the controls are not disabled: the session takes the choice and keeps it.
    #[test]
    fn toward_a_host_without_quality_the_controls_are_disabled_and_say_why() {
        let enabled = |model: &SessionModel| -> Vec<(String, bool)> {
            rows(model, Popover::Quality)
                .into_iter()
                .map(|row| (row.id, row.is_enabled))
                .collect()
        };
        let unsupported = SessionModel {
            quality: Some(status(
                QualityAvailability::HostUnsupported,
                QualitySettings::default(),
            )),
            ..SessionModel::default()
        };
        for (id, is_enabled) in enabled(&unsupported) {
            let is_viewers_own = id == "statistics"
                || id.starts_with("scale-mode-")
                || id.starts_with("frame-rate-")
                || id.starts_with("codec-");
            assert_eq!(is_enabled, is_viewers_own, "{id}");
        }
        let sections = unsupported.sections(Popover::Quality);
        assert_eq!(
            sections[0].note.as_deref(),
            Some("This host's version does not support quality controls")
        );

        let unanswered = SessionModel {
            quality: Some(status(
                QualityAvailability::Unknown,
                QualitySettings::default(),
            )),
            ..SessionModel::default()
        };
        let nothing_yet = SessionModel::default();
        for model in [&unanswered, &nothing_yet] {
            assert!(enabled(model).iter().all(|(_, is_enabled)| *is_enabled));
            assert_eq!(model.sections(Popover::Quality)[0].note, None);
        }
    }

    #[test]
    fn a_mode_row_changes_only_the_mode_and_a_preset_changes_everything_but_the_filter() {
        let asked = QualitySettings {
            mode: QualityMode::Auto,
            scale_permille: 700,
            priority: 3,
            max_fps: 60,
            max_bitrate_kbps: 8000,
            reduce_audio: true,
            filter: QualityFilter::Sharp,
        };
        let model = with_quality(asked);
        assert_eq!(
            row(&model, Popover::Quality, "manual").unwrap().action,
            RowAction::SetQuality(QualitySettings {
                mode: QualityMode::Manual,
                ..asked
            })
        );
        assert_eq!(
            row(&model, Popover::Quality, "auto").unwrap().action,
            RowAction::SetQuality(asked),
            "the chosen mode again asks for what stands"
        );
        for (id, preset) in [
            ("sharp-text", QualityPreset::SharpText),
            ("smooth-motion", QualityPreset::SmoothMotion),
            ("low-bandwidth", QualityPreset::LowBandwidth),
        ] {
            let chosen = row(&model, Popover::Quality, id).unwrap();
            assert_eq!(
                chosen.action,
                RowAction::SetQuality(QualitySettings {
                    filter: QualityFilter::Sharp,
                    ..QualitySettings::preset(preset)
                }),
                "{id}"
            );
            assert!(!chosen.closes_popover);
        }
        assert_eq!(
            row(&model, Popover::Quality, "sharp-text").unwrap().title,
            "Sharp text"
        );
    }

    #[test]
    fn the_resolution_slider_steps_five_percent_up_to_the_window_fit() {
        let mut model = with_quality(QualitySettings {
            scale_permille: 650,
            ..QualitySettings::default()
        });
        let at = |model: &SessionModel| slider(model, "scale");
        assert_eq!(
            at(&model),
            SliderRow {
                min: 10,
                max: 100,
                step: 5,
                large_step: 10,
                value: 65,
                text: "65 %".to_owned()
            },
            "neither the host's size nor the fit is known yet"
        );
        // A 3840-wide host cannot go under the 960-pixel floor: a quarter, which is 25 %.
        model.quality.as_mut().unwrap().native_width = Some(3840);
        model.quality.as_mut().unwrap().native_height = Some(2160);
        assert_eq!(at(&model).min, 25);
        model.quality.as_mut().unwrap().native_width = Some(1920);
        model.quality.as_mut().unwrap().native_height = Some(1080);
        assert_eq!(at(&model).min, 50, "960 of 1920 is half");
        // 960 of 2736 is 35.09 percent: 35 percent would capture 957 pixels, under the floor.
        model.quality.as_mut().unwrap().native_width = Some(2736);
        model.quality.as_mut().unwrap().native_height = Some(1824);
        assert_eq!(
            at(&model).min,
            40,
            "rounded up to a step, never under the floor"
        );
        model.quality.as_mut().unwrap().fit_permille = Some(735);
        let narrowed = at(&model);
        assert_eq!(
            narrowed.max, 70,
            "down to a whole step: nothing above the fit"
        );
        assert_eq!(narrowed.value, 65);
        // Asked for more than the window shows: the thumb stops at the top, the words say
        // what was asked.
        model.wanted = Some(QualitySettings {
            scale_permille: 1000,
            ..QualitySettings::default()
        });
        let over = at(&model);
        assert_eq!((over.value, over.text.as_str()), (70, "100 %"));
        model.quality.as_mut().unwrap().fit_permille = Some(20);
        assert!(at(&model).max > at(&model).min, "a range with room to move");
        model.quality.as_mut().unwrap().native_width = Some(300);
        model.quality.as_mut().unwrap().native_height = Some(200);
        assert!(at(&model).min <= 100, "a host smaller than the floor");
        assert!(at(&model).max > at(&model).min);
    }

    #[test]
    fn a_slider_value_becomes_the_setting_it_stands_for() {
        let base = QualitySettings::default();
        assert_eq!(QualityField::Scale.apply(base, 70).scale_permille, 700);
        assert_eq!(QualityField::Priority.apply(base, 4).priority, 4);
        assert_eq!(QualityField::MaxFps.apply(base, 0).max_fps, 0);
        assert_eq!(QualityField::MaxFps.apply(base, 3).max_fps, 60);
        assert_eq!(
            QualityField::MaxFps.apply(base, 99).max_fps,
            120,
            "past the last stop is the last"
        );
        assert_eq!(
            QualityField::MaxBitrate.apply(base, 3).max_bitrate_kbps,
            4000
        );
        assert_eq!(QualityField::MaxBitrate.apply(base, 0).max_bitrate_kbps, 0);
        // Only its own field moves, and the mode stays what it was.
        let moved = QualityField::Priority.apply(
            QualitySettings {
                mode: QualityMode::Manual,
                max_fps: 30,
                ..base
            },
            1,
        );
        assert_eq!((moved.mode, moved.max_fps), (QualityMode::Manual, 30));
        // Every setting a slider can ask for is one the core takes.
        for index in 0..FPS_STOPS.len() as u32 {
            let fps = QualityField::MaxFps.apply(base, index).max_fps;
            assert!(fps == 0 || (quality::MIN_FPS..=quality::MAX_FPS).contains(&fps));
        }
        for index in 0..BITRATE_STOPS_KBPS.len() as u32 {
            let kbps = QualityField::MaxBitrate.apply(base, index).max_bitrate_kbps;
            assert!(kbps == 0 || kbps >= quality::MIN_BITRATE_KBPS);
        }
    }

    #[test]
    fn the_limit_sliders_stand_at_the_nearest_stop_and_say_the_real_value() {
        let model = with_quality(QualitySettings {
            max_fps: 50,
            max_bitrate_kbps: 2500,
            ..QualitySettings::default()
        });
        let fps = slider(&model, "fps");
        assert_eq!((fps.min, fps.max, fps.step), (0, 4, 1));
        assert_eq!((fps.value, fps.text.as_str()), (3, "50 fps"));
        let bitrate = slider(&model, "bitrate");
        assert_eq!((bitrate.max, bitrate.value), (5, 2));
        assert_eq!(bitrate.text, "2.5 Mbps");

        let none = with_quality(QualitySettings::default());
        assert_eq!(slider(&none, "fps").value, 0);
        assert_eq!(slider(&none, "fps").text, "No limit");
        assert_eq!(slider(&none, "bitrate").text, "No limit");
        let whole = with_quality(QualitySettings {
            max_bitrate_kbps: 4000,
            ..QualitySettings::default()
        });
        assert_eq!(slider(&whole, "bitrate").text, "4 Mbps");
    }

    #[test]
    fn the_priority_slider_names_its_stops_and_is_spoken_with_where_it_stands() {
        let at = |priority| {
            with_quality(QualitySettings {
                priority,
                ..QualitySettings::default()
            })
        };
        let texts: Vec<String> = (0..=4)
            .map(|priority| slider(&at(priority), "priority").text)
            .collect();
        assert_eq!(texts[0], "Performance");
        assert_eq!(texts[2], "Balanced");
        assert_eq!(texts[4], "Quality");
        assert_eq!(
            texts.iter().collect::<BTreeSet<_>>().len(),
            5,
            "five stops, five names"
        );
        let balanced = row(&at(2), Popover::Quality, "priority").unwrap();
        assert_eq!(balanced.spoken, "Priority, Balanced");
    }

    /// Sound shares the setting only once a host settles `audio` (there is no sound lane
    /// before), and a reduction the host's policy has made is said beside it.
    #[test]
    fn reduce_sound_is_offered_once_the_host_settles_audio_and_says_when_it_is_reduced() {
        let mut model = with_quality(auto_settings());
        assert!(row(&model, Popover::Quality, "reduce-sound").is_none());
        model.features = vec!["audio".to_owned()];
        let reduce = row(&model, Popover::Quality, "reduce-sound").unwrap();
        assert_eq!(reduce.style, RowStyle::Toggle(true));
        assert_eq!(reduce.title, "Reduce sound quality on a poor connection");
        assert_eq!(
            reduce.action,
            RowAction::SetQuality(QualitySettings {
                reduce_audio: false,
                ..auto_settings()
            })
        );
        let note = |model: &SessionModel| {
            model
                .sections(Popover::Quality)
                .into_iter()
                .find(|section| section.rows.iter().any(|row| row.id == "reduce-sound"))
                .and_then(|section| section.note)
        };
        assert_eq!(note(&model), None);
        model.quality.as_mut().unwrap().sound_point = Some(SoundPoint::Reduced);
        assert_eq!(note(&model).as_deref(), Some("Sound reduced"));
    }

    fn sounding() -> SessionModel {
        SessionModel {
            state: SessionState::Presenting,
            features: vec!["input".to_owned(), "audio".to_owned()],
            audio: AudioState::Playing,
            ..SessionModel::default()
        }
    }

    /// The pill's Sound control, as the macOS app's: only while a session that settled
    /// `audio` runs, between the clipboard and fullscreen, with the core's label, and
    /// opening the Sound popover; an ended session plays nothing.
    #[test]
    fn the_sound_control_is_in_the_pill_only_while_a_session_that_settled_audio_runs() {
        let silent = SessionModel {
            features: vec!["input".to_owned(), "clipboard".to_owned()],
            ..sounding()
        };
        let has_sound = |model: &SessionModel| {
            model
                .pill_items()
                .iter()
                .any(|item| item.kind == PillKind::Sound)
        };
        assert!(!has_sound(&silent), "the host did not answer audio");
        let mut model = sounding();
        let kinds: Vec<PillKind> = model.pill_items().iter().map(|item| item.kind).collect();
        assert_eq!(
            kinds,
            [
                PillKind::Path,
                PillKind::Quality,
                PillKind::Keyboard,
                PillKind::Sound,
                PillKind::Fullscreen,
                PillKind::Disconnect
            ]
        );
        let sound = model.pill_items().remove(3);
        assert_eq!(sound.spoken, pill_label(PillControl::Sound, false).unwrap());
        assert_eq!(PillKind::Sound.popover(), Some(Popover::Sound));
        model.state = SessionState::Ended {
            reason: EndedReason::HostEnded,
        };
        assert!(!has_sound(&model), "an ended session plays nothing");
    }

    /// Mute is asked of the window and shows what the session holds; the volume slider runs
    /// from nothing to full in 5 % steps, starts full and says its percent.
    #[test]
    fn mute_and_volume_are_asked_of_the_window_and_show_what_the_session_holds() {
        let mut model = sounding();
        let mute = row(&model, Popover::Sound, "mute").unwrap();
        assert_eq!(
            mute.style,
            RowStyle::Toggle(false),
            "a session starts unmuted"
        );
        assert_eq!(mute.title, rdx_words::audio::MUTE);
        assert_eq!(mute.action, RowAction::SetMuted(true));
        model.is_muted = true;
        let muted = row(&model, Popover::Sound, "mute").unwrap();
        assert_eq!(muted.style, RowStyle::Toggle(true));
        assert_eq!(muted.spoken, format!("{}, on", rdx_words::audio::MUTE));
        assert_eq!(muted.action, RowAction::SetMuted(false));

        let full = row(&model, Popover::Sound, "volume").unwrap();
        let RowStyle::Slider(slider) = &full.style else {
            panic!("a slider")
        };
        assert_eq!((slider.min, slider.max, slider.step), (0, 100, 5));
        assert_eq!(slider.value, 100, "a session starts at full volume");
        assert_eq!(slider.text, words::quality_percent(100));
        assert_eq!(full.title, rdx_words::audio::VOLUME);
        assert_eq!(full.action, RowAction::SlideVolume);
        assert_eq!(
            [volume_gain(40), volume_gain(150)],
            [0.4, 1.0],
            "a linear gain from 0 to 1"
        );
        model.volume = 0.4;
        let lower = row(&model, Popover::Sound, "volume").unwrap();
        let RowStyle::Slider(slider) = lower.style else {
            panic!("a slider")
        };
        assert_eq!(slider.value, 40);
        assert_eq!(slider.text, words::quality_percent(40));
    }

    /// The popover's line is the core's (`sound_note`): the host's two states read the
    /// spec's sentences, a computer with no output says so, sound that plays or a silent host
    /// reads nothing, and mute and volume stay usable whatever the state.
    #[test]
    fn the_sound_popover_says_why_nothing_plays() {
        let said = [
            (
                AudioState::HostOff,
                Some("The host has turned sound sharing off."),
            ),
            (
                AudioState::HostPaused,
                Some("Sound is paused for a slow connection."),
            ),
            (
                AudioState::NoOutput,
                Some(rdx_words::audio::NO_SOUND_OUTPUT),
            ),
            (AudioState::Playing, None),
            (AudioState::Idle, None),
        ];
        for (audio, sentence) in said {
            let model = SessionModel {
                audio,
                ..sounding()
            };
            let sections = model.sections(Popover::Sound);
            let note = sections.iter().find_map(|section| section.note.as_deref());
            assert_eq!(note, sentence, "{audio:?}");
            let rows = rows(&model, Popover::Sound);
            assert!(rows.iter().all(|row| row.is_enabled), "{audio:?}");
        }
    }

    /// A report of the core can be older than a change this window just asked for: the
    /// controls follow the window's, so the next change is made on top of the last one.
    #[test]
    fn what_this_window_asked_for_stands_over_what_the_core_last_reported() {
        let reported = QualitySettings {
            priority: 1,
            ..QualitySettings::default()
        };
        let mut model = with_quality(reported);
        assert_eq!(model.settings(), reported);
        let asked = QualitySettings {
            priority: 4,
            ..reported
        };
        model.wanted = Some(asked);
        assert_eq!(model.settings(), asked);
        assert_eq!(slider(&model, "priority").value, 4);
        assert_eq!(
            SessionModel::default().settings(),
            QualitySettings::default()
        );
    }

    #[test]
    fn a_notice_becomes_a_toast_with_its_action_and_not_showing_it_again_for_the_host() {
        let notice = |reason, action| QualityNotice { reason, action };
        let slow = toast_text(notice(
            QualityCondition::BandwidthLimited,
            NoticeAction::SwitchToAuto,
        ))
        .unwrap();
        assert_eq!(
            slow.message,
            "The connection is too slow for this picture. A lower resolution would keep it smooth."
        );
        assert_eq!(
            slow.actions,
            ["Switch to Auto", "Don't show again for this host"]
        );
        let lossy = toast_text(notice(
            QualityCondition::Lossy,
            NoticeAction::OpenQualitySettings,
        ))
        .unwrap();
        assert_eq!(lossy.actions[0], "Open quality settings");
        for no_sentence in [
            QualityCondition::Good,
            QualityCondition::Metered,
            QualityCondition::Other(99),
        ] {
            assert_eq!(
                toast_text(notice(no_sentence, NoticeAction::OpenQualitySettings)),
                None,
                "{no_sentence:?} has nothing to say"
            );
        }

        let switch = notice(QualityCondition::HostBusy, NoticeAction::SwitchToAuto);
        assert_eq!(toast_choice(switch, 0), Some(ToastChoice::SwitchToAuto));
        assert_eq!(toast_choice(switch, 1), Some(ToastChoice::DontShowForHost));
        assert_eq!(toast_choice(switch, 2), None);
        let open = notice(QualityCondition::Lossy, NoticeAction::OpenQualitySettings);
        assert_eq!(toast_choice(open, 0), Some(ToastChoice::OpenSettings));
        assert_eq!(toast_choice(open, 1), Some(ToastChoice::DontShowForHost));
    }

    #[test]
    fn switching_to_auto_changes_the_mode_and_keeps_everything_else() {
        let manual = QualitySettings {
            mode: QualityMode::Manual,
            scale_permille: 500,
            priority: 1,
            max_fps: 30,
            max_bitrate_kbps: 4000,
            reduce_audio: false,
            filter: QualityFilter::Bilinear,
        };
        assert_eq!(
            switch_to_auto(manual),
            QualitySettings {
                mode: QualityMode::Auto,
                ..manual
            }
        );
    }

    /// A panel of the host's numbers shows a dash for every number the host has not given,
    /// which toward a host without quality is eight rows of nothing: those rows stay out.
    #[test]
    fn the_statistics_rows_without_a_number_are_not_shown() {
        let mut model = SessionModel::default();
        assert!(model.stat_rows().is_empty(), "no numbers sampled yet");
        model.stats = Some(SessionStats {
            encoded_width: Some(1920),
            encoded_height: Some(1080),
            frames_presented_per_second: Some(59.9),
            ..SessionStats::default()
        });
        let labels: Vec<String> = model.stat_rows().into_iter().map(|row| row.label).collect();
        assert_eq!(labels, ["Picture", "Presented", "Loss events"]);
        assert!(model
            .stat_rows()
            .iter()
            .all(|row| row.value != "–" && !row.value.is_empty()));
    }

    #[test]
    fn a_setting_that_was_not_saved_is_said_in_the_popovers_that_hold_a_setting() {
        let mut model = SessionModel::default();
        let unsaved = |model: &SessionModel, popover| {
            model
                .sections(popover)
                .into_iter()
                .find(|section| section.id == "unsaved")
                .and_then(|section| section.note)
        };
        let holding = [
            Popover::Path,
            Popover::Quality,
            Popover::Keyboard,
            Popover::Microphone,
        ];
        for popover in holding {
            assert_eq!(unsaved(&model, popover), None);
        }
        model.is_settings_unsaved = true;
        for popover in holding {
            assert_eq!(
                unsaved(&model, popover).as_deref(),
                Some("The viewer settings could not be saved.")
            );
        }
        assert_eq!(
            unsaved(&model, Popover::Clipboard),
            None,
            "the clipboard menu holds no setting"
        );
    }

    #[test]
    fn the_hint_is_the_cores_for_the_input_state() {
        let mut model = SessionModel::default();
        assert_eq!(model.hint(), None, "nothing before the host answers");
        model.input = Some(InputState::Released);
        assert_eq!(
            model.hint().as_deref(),
            Some("Click or Tab to the desktop to control")
        );
        model.input = Some(InputState::ViewOnly);
        model.is_this_device = true;
        assert_eq!(
            model.hint().as_deref(),
            Some("View only · This is your device")
        );
    }

    /// The release chord the hint names is the one the session's shortcut keys make.
    #[test]
    fn the_hint_names_the_release_chord_of_the_sessions_shortcut_keys() {
        let mut model = SessionModel {
            input: Some(InputState::Controlling),
            ..SessionModel::default()
        };
        #[cfg(target_os = "macos")]
        let (standard, alt_shift) = (
            "Controlling · Escape goes remote · Control+Option+Shift+Escape releases",
            "Controlling · Escape goes remote · Option+Shift+Escape releases",
        );
        #[cfg(not(target_os = "macos"))]
        let (standard, alt_shift) = (
            "Controlling · Escape goes remote · Ctrl+Alt+Shift+Escape releases",
            "Controlling · Escape goes remote · Alt+Shift+Escape releases",
        );
        assert_eq!(model.hint().as_deref(), Some(standard));
        model.shortcut_keys = ShortcutKeys::AltShift;
        assert_eq!(model.hint().as_deref(), Some(alt_shift));
    }

    #[test]
    fn a_connecting_session_says_so_with_cancel_and_a_presenting_one_has_no_card() {
        let connecting = card(SessionState::Connecting, context("Studio")).unwrap();
        assert_eq!(connecting.title.as_deref(), Some("Connecting to Studio…"));
        assert_eq!(actions(&connecting), [CardAction::Cancel]);
        assert_eq!(
            connecting.buttons[0].title, "Cancel",
            "the button says the core's action in words"
        );
        let told = CardContext {
            reported: Some("Asking Tailscale".into()),
            ..context("Studio")
        };
        assert_eq!(
            card(SessionState::Connecting, told)
                .unwrap()
                .sentence
                .as_deref(),
            Some("Asking Tailscale")
        );
        assert_eq!(card(SessionState::Presenting, context("Studio")), None);
    }

    #[test]
    fn reconnecting_adds_the_reason_after_two_seconds() {
        let state = SessionState::Recovering {
            reason: AttemptReason::LivenessTimeout,
        };
        let early = card(state, context("Studio")).unwrap();
        assert_eq!(early.title.as_deref(), Some("Reconnecting…"));
        assert_eq!(early.sentence, None);
        assert_eq!(actions(&early), [CardAction::Cancel]);
        let late = card(
            state,
            CardContext {
                elapsed_ms: 2000,
                reported: Some("The host went quiet.".into()),
                ..context("Studio")
            },
        )
        .unwrap();
        assert_eq!(late.sentence.as_deref(), Some("The host went quiet."));
    }

    #[test]
    fn an_end_the_person_did_not_ask_for_says_why_and_a_refused_device_gets_no_retry() {
        let stopped = card(
            SessionState::Ended {
                reason: EndedReason::HostStopped,
            },
            context("Studio"),
        )
        .unwrap();
        assert_eq!(stopped.title, None);
        assert_eq!(stopped.sentence.as_deref(), Some("The host stopped."));
        assert_eq!(actions(&stopped), [CardAction::TryAgain, CardAction::Close]);

        let removed = card(
            SessionState::Ended {
                reason: EndedReason::AccessRemoved,
            },
            context("Studio"),
        )
        .unwrap();
        assert_eq!(actions(&removed), [CardAction::Close]);

        let refused = card(
            SessionState::Failed {
                reason: FailReason::Unauthorized,
            },
            context("Studio"),
        )
        .unwrap();
        assert_eq!(actions(&refused), [CardAction::Close]);

        assert_eq!(
            card(
                SessionState::Ended {
                    reason: EndedReason::Closed
                },
                context("Studio")
            ),
            None,
            "a close the person asked for leaves no card"
        );
    }

    #[test]
    fn a_window_that_cannot_start_the_session_again_offers_only_to_close() {
        let state = SessionState::Ended {
            reason: EndedReason::HostEnded,
        };
        let stuck = card(
            state,
            CardContext {
                can_retry: false,
                ..context("Studio")
            },
        )
        .unwrap();
        assert_eq!(actions(&stuck), [CardAction::Close]);
        assert_eq!(
            stuck.sentence.as_deref(),
            Some("The host ended the session.")
        );
        // Clearing a host's saved key joins it again, so it goes with Try Again.
        let key_refused = SessionState::Failed {
            reason: FailReason::HostKeyMismatch,
        };
        let offered = card(key_refused, context("Studio")).unwrap();
        let clears = [CardAction::ForgetHostKey, CardAction::Close];
        assert_eq!(actions(&offered), clears);
        let stuck = CardContext {
            can_retry: false,
            ..context("Studio")
        };
        assert_eq!(
            actions(&card(key_refused, stuck).unwrap()),
            [CardAction::Close]
        );
        // Once cleared the card says so, and joining again is Try Again, a step of its own.
        let told = "Cleared the key saved for Studio.".to_owned();
        let cleared = CardContext {
            forgetting: Some(HostKeyForgetting::Cleared { told: told.clone() }),
            ..context("Studio")
        };
        let cleared = card(key_refused, cleared).unwrap();
        assert_eq!(cleared.sentence, Some(told.clone()));
        let joins = [CardAction::TryAgain, CardAction::Close];
        assert_eq!(actions(&cleared), joins);
        let stuck = CardContext {
            can_retry: false,
            forgetting: Some(HostKeyForgetting::Cleared { told }),
            ..context("Studio")
        };
        assert_eq!(
            actions(&card(key_refused, stuck).unwrap()),
            [CardAction::Close]
        );
    }

    #[test]
    fn a_live_session_whose_video_is_being_restored_says_so_and_then_that_it_could_not() {
        let retrying = card(
            SessionState::Presenting,
            CardContext {
                video: VideoHealth::Retrying,
                ..context("Studio")
            },
        )
        .unwrap();
        assert_eq!(retrying.title.as_deref(), Some("Restoring video…"));
        assert!(retrying.buttons.is_empty());
        let gave_up = card(
            SessionState::Presenting,
            CardContext {
                video: VideoHealth::GaveUp,
                ..context("Studio")
            },
        )
        .unwrap();
        assert_eq!(
            gave_up.title.as_deref(),
            Some("Video could not be restored")
        );
        assert_eq!(actions(&gave_up), [CardAction::Close]);
        // A session that is over says why it is over, not that the video is gone.
        let over = card(
            SessionState::Ended {
                reason: EndedReason::HostStopped,
            },
            CardContext {
                video: VideoHealth::GaveUp,
                ..context("Studio")
            },
        )
        .unwrap();
        assert_eq!(over.sentence.as_deref(), Some("The host stopped."));
    }

    /// Microphone chrome contract:
    /// - `PillKind::Microphone` appears right after `PillKind::Sound` when mic is available
    ///   AND remains visible when host reports `DriverMissing` (showing `MIC_HOST_DRIVER_MISSING`).
    /// - `mic_active_indicator` and `PillItem::is_live` are true ONLY while `MicUiState::Active`.
    /// - Microphone popover exposes toggle, live meter, Toggle/Hold-to-Talk mode radios, and
    ///   input device list when supplied.
    #[test]
    fn microphone_pill_placement_driver_missing_visibility_live_indicator_and_popover() {
        let mut model = SessionModel {
            features: vec!["audio".to_owned()],
            audio: AudioState::Idle,
            ..SessionModel::default()
        };
        assert!(!model.has_microphone());
        assert!(!model.mic_active_indicator);

        // DriverMissing keeps the control visible with clear guidance note.
        model.set_mic_state(MicUiState::DriverMissing);
        assert!(model.has_microphone());
        assert!(!model.mic_active_indicator);
        let kinds: Vec<_> = model.pill_items().into_iter().map(|i| i.kind).collect();
        let sound_idx = kinds.iter().position(|&k| k == PillKind::Sound).unwrap();
        let mic_idx = kinds
            .iter()
            .position(|&k| k == PillKind::Microphone)
            .unwrap();
        assert_eq!(
            mic_idx,
            sound_idx + 1,
            "Microphone must sit right beside Sound"
        );
        let popover = model.mic_popover_state();
        assert_eq!(
            popover.note.as_deref(),
            Some(words::MIC_HOST_DRIVER_MISSING)
        );
        assert!(!model.sections(Popover::Microphone)[0].rows[0].is_enabled);

        // Active turns on is_live and mic_active_indicator, and enables popover controls.
        model.set_mic_state(MicUiState::Active);
        model.mic_level = 0.62;
        model.mic_devices = vec![MicInputDevice {
            id: "usb-1".into(),
            name: "Studio USB Mic".into(),
        }];
        model.selected_mic_device = Some("usb-1".into());
        assert!(model.mic_active_indicator);
        let mic_item = model
            .pill_items()
            .into_iter()
            .find(|i| i.kind == PillKind::Microphone)
            .unwrap();
        assert!(mic_item.is_live);
        assert_eq!(mic_item.glyph, GLYPH_MIC);
        assert_eq!(mic_item.kind.popover(), Some(Popover::Microphone));

        let sections = model.sections(Popover::Microphone);
        let toggle_row = row(&model, Popover::Microphone, "mic-toggle").unwrap();
        assert_eq!(toggle_row.action, RowAction::SetMicEnabled(false));
        assert!(toggle_row.is_enabled);
        let meter_row = row(&model, Popover::Microphone, "mic-level").unwrap();
        assert_eq!(meter_row.style, RowStyle::Meter(62));
        let ptt_row = row(&model, Popover::Microphone, "mic-mode-ptt").unwrap();
        assert_eq!(ptt_row.action, RowAction::SetMicMode(MicMode::HoldToTalk));
        let dev_row = row(&model, Popover::Microphone, "mic-device-usb-1").unwrap();
        assert_eq!(dev_row.style, RowStyle::Radio(true));
        assert_eq!(
            dev_row.action,
            RowAction::SelectMicDevice(Some("usb-1".into()))
        );
        let ns_row = row(&model, Popover::Microphone, "mic-noise-suppression").unwrap();
        assert_eq!(ns_row.style, RowStyle::Toggle(model.mic_noise_suppression));
        assert_eq!(
            ns_row.action,
            RowAction::SetMicNoiseSuppression(!model.mic_noise_suppression)
        );
        assert_eq!(sections.len(), 4);

        // Off clears is_live and mic_active_indicator.
        model.set_mic_state(MicUiState::Off);
        assert!(!model.mic_active_indicator);
        let mic_off = model
            .pill_items()
            .into_iter()
            .find(|i| i.kind == PillKind::Microphone)
            .unwrap();
        assert!(!mic_off.is_live);
        assert_eq!(mic_off.glyph, GLYPH_MIC_OFF);
    }

    #[test]
    fn scale_mode_cycles_and_appears_in_quality_popover_except_for_app_stream() {
        assert_eq!(ScaleMode::Fit.next(), ScaleMode::ActualSize);
        assert_eq!(ScaleMode::ActualSize.next(), ScaleMode::Fill);
        assert_eq!(ScaleMode::Fill.next(), ScaleMode::Fit);

        let mut model = SessionModel::default();
        assert_eq!(model.scale_mode, ScaleMode::Fit);
        let fit_row = row(&model, Popover::Quality, "scale-mode-fit").unwrap();
        assert_eq!(fit_row.style, RowStyle::Radio(true));
        assert_eq!(fit_row.action, RowAction::SetScaleMode(ScaleMode::Fit));
        let fill_row = row(&model, Popover::Quality, "scale-mode-fill").unwrap();
        assert_eq!(fill_row.style, RowStyle::Radio(false));
        assert_eq!(fill_row.action, RowAction::SetScaleMode(ScaleMode::Fill));

        model.scale_mode = ScaleMode::ActualSize;
        let actual_row = row(&model, Popover::Quality, "scale-mode-actual").unwrap();
        assert_eq!(actual_row.style, RowStyle::Radio(true));

        model.is_app_stream = true;
        assert!(row(&model, Popover::Quality, "scale-mode-fit").is_none());
    }
}
