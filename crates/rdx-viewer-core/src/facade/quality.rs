//! Quality controls (`docs/superpowers/specs/2026-10-07-quality-controls-design.md`, "Facade,
//! shell and persistence"): the settings one session asks for, what the host has in force,
//! the poor-connection notice, and the session's calls for them.
//!
//! The same values on every platform. Owned values and plain enums: a QUALITY_REQUEST and a
//! QUALITY_STATE are `rdx_input::quality`'s, and their wire numbers stay there; what crosses
//! the facade names a condition, a change or a reason by its word, and a number this version
//! does not know as `Other`, never as an error.
//!
//! A session sends what is asked for only to a host that answered `quality`; toward one that
//! did not, the status says [`QualityAvailability::HostUnsupported`] and the filter still
//! applies. [`SessionEvents::on_quality`](super::SessionEvents::on_quality) gives each change
//! of the status. The notice is the core's decision (`crate::quality::notice`): a shell draws
//! what [`SessionEvents::on_notice`](super::SessionEvents::on_notice) gives and calls back.

use super::session::ViewerSession;
use std::fmt;

/// Who chooses the size: the host's policy (auto), under the person's scale, or the person.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityMode {
    Auto,
    Manual,
}

/// How the presenter scales the picture. It is the viewer's alone and never sent.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityFilter {
    /// `Sharp` when the drawable's long edge is at least 1.15 times the frame's, nearest at
    /// 1:1, bilinear otherwise.
    Auto,
    Bilinear,
    /// An edge-adaptive upscale and a contrast-adaptive sharpen.
    Sharp,
}

/// The presets, which are manual settings ("Controls", Presets).
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityPreset {
    Native,
    SharpText,
    SmoothMotion,
    LowBandwidth,
}

/// What a session asks for ("Controls").
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualitySettings {
    pub mode: QualityMode,
    /// 1 to 1000, of the host display's native long edge; an upper bound in auto.
    pub scale_permille: u16,
    /// 0 (performance) to 4 (quality), in both modes; a bias in auto.
    pub priority: u8,
    /// 0 for none, or 5 to 240.
    pub max_fps: u8,
    /// 0 for none, or at least 500.
    pub max_bitrate_kbps: u32,
    /// "Reduce sound quality on a poor connection".
    pub reduce_audio: bool,
    pub filter: QualityFilter,
}

impl Default for QualitySettings {
    /// The spec's defaults while auto has not passed its rule (section 14): manual at the
    /// window fit (the full scale) and the middle priority, no limits, sound reduction off
    /// (as in manual) and the automatic filter.
    fn default() -> Self {
        Self::from_shared(rdx_input::quality::Settings::default())
    }
}

impl QualitySettings {
    /// A preset's settings: manual, so sound reduction is off, with the automatic filter.
    pub fn preset(preset: QualityPreset) -> Self {
        let preset = match preset {
            QualityPreset::Native => rdx_input::quality::Preset::Native,
            QualityPreset::SharpText => rdx_input::quality::Preset::SharpText,
            QualityPreset::SmoothMotion => rdx_input::quality::Preset::SmoothMotion,
            QualityPreset::LowBandwidth => rdx_input::quality::Preset::LowBandwidth,
        };
        Self::from_shared(rdx_input::quality::Settings::preset(preset))
    }

    pub fn shared(self) -> rdx_input::quality::Settings {
        rdx_input::quality::Settings {
            manual: self.mode == QualityMode::Manual,
            scale_permille: self.scale_permille,
            priority: self.priority,
            max_fps: self.max_fps,
            max_bitrate_kbps: self.max_bitrate_kbps,
            reduce_audio: self.reduce_audio,
        }
    }

    pub fn from_shared(settings: rdx_input::quality::Settings) -> Self {
        Self {
            mode: if settings.manual {
                QualityMode::Manual
            } else {
                QualityMode::Auto
            },
            scale_permille: settings.scale_permille,
            priority: settings.priority,
            max_fps: settings.max_fps,
            max_bitrate_kbps: settings.max_bitrate_kbps,
            reduce_audio: settings.reduce_audio,
            filter: QualityFilter::Auto,
        }
    }
}

/// [`QualitySettings::preset`], for a binding, which carries no function of a record.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn quality_preset(preset: QualityPreset) -> QualitySettings {
    QualitySettings::preset(preset)
}

/// Why settings were not taken.
#[cfg_attr(feature = "bindings", derive(uniffi::Error))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityError {
    /// A value outside its range, or a flag that is no quality flag or lacks its value.
    Invalid,
    /// The session cannot take settings now: it is over.
    Unavailable,
}

/// A binding gives an error to the other language with its text.
impl fmt::Display for QualityError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Invalid => "a quality setting is outside its range",
            Self::Unavailable => "the session cannot take quality settings now",
        })
    }
}

/// Whether the host takes quality settings.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityAvailability {
    /// The host has not answered yet.
    Unknown,
    /// The host answered `quality`.
    Available,
    /// The host did not: the controls are shown disabled, with
    /// `rdx_words::quality::HOST_UNSUPPORTED`; the filter still works.
    HostUnsupported,
}

/// What the host held to its bounds.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QualityClamped {
    pub size: bool,
    pub fps: bool,
    pub bitrate: bool,
}

/// Which actuators the host can move.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QualityLive {
    pub size: bool,
    pub max_qp: bool,
    pub fps: bool,
}

/// What the host's policy found ("Stats and reasons").
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QualityCondition {
    Good,
    BandwidthLimited,
    Lossy,
    HighJitter,
    Relayed,
    HostBusy,
    ViewerBusy,
    Metered,
    /// A number this version does not know; it displays as "other".
    Other(u8),
}

/// What the policy last changed.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QualityChange {
    /// The spec's `none`, named apart so that a binding's `Optional.none` stays its own.
    NoChange,
    SizeDown,
    SizeUp,
    FpsDown,
    FpsUp,
    Sharper,
    Softer,
    CeilingDown,
    CeilingUp,
    /// A number this version does not know.
    Other(u8),
}

/// Why the policy last changed something.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QualityReason {
    /// The spec's `none`, named apart so that a binding's `Optional.none` stays its own.
    NoReason,
    Requested,
    Window,
    Bandwidth,
    Loss,
    Relay,
    EncoderSlow,
    DecoderSlow,
    DisplayRate,
    Metered,
    Recovered,
    ProbeFailed,
    HostLimit,
    /// A number this version does not know.
    Other(u8),
}

/// The host policy's sound point ("Sound on a poor connection").
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundPoint {
    Full,
    Reduced,
    Paused,
}

/// Where quality stands: what the session asked for and, from the newest QUALITY_STATE,
/// what the host has in force. A number the host has not reported is None.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityStatus {
    pub availability: QualityAvailability,
    /// A change was asked for and no state has echoed it yet.
    pub pending: bool,
    pub requested: QualitySettings,
    /// The host display's native size, which the stream's parameter sets disclose too.
    pub native_width: Option<u32>,
    pub native_height: Option<u32>,
    pub capture_width: Option<u32>,
    pub capture_height: Option<u32>,
    /// The window fit, one captured pixel per displayed pixel, in permille of the native
    /// long edge: the usable top of a scale slider.
    pub fit_permille: Option<u16>,
    pub fps_cap: Option<u32>,
    pub max_qp: Option<u32>,
    pub target_bitrate_kbps: Option<u32>,
    pub ceiling_kbps: Option<u32>,
    pub clamped: QualityClamped,
    pub condition: Option<QualityCondition>,
    pub last_change: Option<QualityChange>,
    pub last_reason: Option<QualityReason>,
    pub last_change_age_ms: Option<u32>,
    pub live: QualityLive,
    /// None while the host reports none.
    pub sound_point: Option<SoundPoint>,
}

impl QualityStatus {
    /// Nothing known of the host yet: what a session reports before its host answered.
    pub(crate) fn unknown(requested: QualitySettings) -> Self {
        Self {
            availability: QualityAvailability::Unknown,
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
            clamped: QualityClamped::default(),
            condition: None,
            last_change: None,
            last_reason: None,
            last_change_age_ms: None,
            live: QualityLive::default(),
            sound_point: None,
        }
    }
}

/// The poor-connection notice ("Poor-connection notice"): its reason, whose sentence is
/// `notice_sentence`'s, and the one action offered with it.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityNotice {
    pub reason: QualityCondition,
    pub action: NoticeAction,
}

#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeAction {
    /// Calls [`ViewerSession::set_quality`] with the mode changed and everything else kept.
    SwitchToAuto,
    OpenQualitySettings,
}

/// What a dismissal silences: the notice's reason for this session, or every notice for
/// this host, saved with its settings until a reset.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeScope {
    Session,
    Host,
}

/// What a shell's quality flags ask for ("Shell"): `--quality`, `--scale`, `--priority`,
/// `--max-fps`, `--max-bitrate`, `--preset`, `--filter` and `--no-remember`. The two fields
/// go into [`StartOptions`](super::StartOptions) as they are.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualityFlags {
    /// None when no flag but `--no-remember` was given.
    pub quality: Option<QualitySettings>,
    /// `--no-remember`.
    pub forget_quality: bool,
}

/// The quality flags of a shell's arguments, the flags and their values in order and
/// nothing else, for the macOS and the Windows shell alike ("Shell"):
///
/// ```text
/// --quality auto|manual        --scale <10-100>         percent of the host's native long edge
/// --priority <0-4>             --max-fps <5-240>        --max-bitrate <Mbps>
/// --preset sharp-text|smooth-motion|low-bandwidth
/// --filter auto|bilinear|sharp --no-remember
/// ```
///
/// A preset is the base the other flags change. `--scale`, `--priority` or `--preset`
/// without `--quality` mean manual, and sound reduction follows the mode (on in auto, off in
/// manual). `--max-bitrate` takes up to three decimals and at least 0.5. A flag given twice,
/// one this list does not have, a value outside its range and a missing value are
/// [`QualityError::Invalid`].
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn parse_quality_flags(arguments: Vec<String>) -> Result<QualityFlags, QualityError> {
    let mut flags = Flags::default();
    let mut arguments = arguments.iter().map(String::as_str);
    while let Some(flag) = arguments.next() {
        if flag == "--no-remember" {
            once(&mut flags.forget, true)?;
            continue;
        }
        let value = arguments.next().ok_or(QualityError::Invalid)?;
        match flag {
            "--quality" => once(&mut flags.mode, mode_named(value)?)?,
            "--scale" => once(&mut flags.scale, number_in(value, 10, 100)? * 10)?,
            "--priority" => once(&mut flags.priority, number_in(value, 0, 4)?)?,
            "--max-fps" => once(&mut flags.max_fps, number_in(value, 5, 240)?)?,
            "--max-bitrate" => once(&mut flags.max_bitrate, kbps_of(value)?)?,
            "--preset" => once(&mut flags.preset, preset_named(value)?)?,
            "--filter" => once(&mut flags.filter, filter_named(value)?)?,
            _ => return Err(QualityError::Invalid),
        }
    }
    Ok(flags.into_flags())
}

/// The flags as they were read, each once and in its range.
#[derive(Default)]
struct Flags {
    mode: Option<QualityMode>,
    scale: Option<u16>,
    priority: Option<u16>,
    max_fps: Option<u16>,
    max_bitrate: Option<u32>,
    preset: Option<QualityPreset>,
    filter: Option<QualityFilter>,
    forget: Option<bool>,
}

impl Flags {
    fn into_flags(self) -> QualityFlags {
        let forget_quality = self.forget.unwrap_or(false);
        let is_any = self.mode.is_some()
            || self.scale.is_some()
            || self.priority.is_some()
            || self.max_fps.is_some()
            || self.max_bitrate.is_some()
            || self.preset.is_some()
            || self.filter.is_some();
        if !is_any {
            return QualityFlags {
                quality: None,
                forget_quality,
            };
        }
        let means_manual = self.scale.is_some() || self.priority.is_some() || self.preset.is_some();
        let implied = if means_manual {
            QualityMode::Manual
        } else {
            QualityMode::Auto
        };
        let mode = self.mode.unwrap_or(implied);
        let base = self
            .preset
            .map_or_else(QualitySettings::default, QualitySettings::preset);
        let byte = |value: Option<u16>, held: u8| {
            value
                .and_then(|value| u8::try_from(value).ok())
                .unwrap_or(held)
        };
        let settings = QualitySettings {
            mode,
            scale_permille: self.scale.unwrap_or(base.scale_permille),
            priority: byte(self.priority, base.priority),
            max_fps: byte(self.max_fps, base.max_fps),
            max_bitrate_kbps: self.max_bitrate.unwrap_or(base.max_bitrate_kbps),
            reduce_audio: mode == QualityMode::Auto,
            filter: self.filter.unwrap_or(base.filter),
        };
        QualityFlags {
            quality: Some(settings),
            forget_quality,
        }
    }
}

/// Sets `slot` to `value`; a flag given a second time is refused.
fn once<T>(slot: &mut Option<T>, value: T) -> Result<(), QualityError> {
    if slot.is_some() {
        return Err(QualityError::Invalid);
    }
    *slot = Some(value);
    Ok(())
}

/// A whole number from `low` to `high`, in plain digits.
fn number_in(text: &str, low: u16, high: u16) -> Result<u16, QualityError> {
    let is_digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let number = is_digits.then(|| text.parse::<u16>().ok()).flatten();
    number
        .filter(|number| (low..=high).contains(number))
        .ok_or(QualityError::Invalid)
}

/// Megabits a second, in plain digits with up to three decimals, as kilobits a second: at
/// least the least bitrate the wire takes.
fn kbps_of(text: &str) -> Result<u32, QualityError> {
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) if !fraction.is_empty() => (whole, fraction),
        Some(_) => return Err(QualityError::Invalid),
        None => (text, ""),
    };
    let is_digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if whole.is_empty() || !is_digits(whole) || !is_digits(fraction) || fraction.len() > 3 {
        return Err(QualityError::Invalid);
    }
    let whole: u32 = whole.parse().map_err(|_| QualityError::Invalid)?;
    let thousandths: u32 = format!("{fraction:0<3}")
        .parse()
        .map_err(|_| QualityError::Invalid)?;
    let kbps = whole
        .checked_mul(1000)
        .and_then(|kbps| kbps.checked_add(thousandths))
        .ok_or(QualityError::Invalid)?;
    if kbps < rdx_input::quality::MIN_BITRATE_KBPS {
        return Err(QualityError::Invalid);
    }
    Ok(kbps)
}

fn mode_named(name: &str) -> Result<QualityMode, QualityError> {
    match name {
        "auto" => Ok(QualityMode::Auto),
        "manual" => Ok(QualityMode::Manual),
        _ => Err(QualityError::Invalid),
    }
}

fn preset_named(name: &str) -> Result<QualityPreset, QualityError> {
    match name {
        "native" => Ok(QualityPreset::Native),
        "sharp-text" => Ok(QualityPreset::SharpText),
        "smooth-motion" => Ok(QualityPreset::SmoothMotion),
        "low-bandwidth" => Ok(QualityPreset::LowBandwidth),
        _ => Err(QualityError::Invalid),
    }
}

fn filter_named(name: &str) -> Result<QualityFilter, QualityError> {
    match name {
        "auto" => Ok(QualityFilter::Auto),
        "bilinear" => Ok(QualityFilter::Bilinear),
        "sharp" => Ok(QualityFilter::Sharp),
        _ => Err(QualityError::Invalid),
    }
}

/// Whether every field of `settings` is in its range ("Controls"), as the wire carries it.
pub(crate) fn is_in_range(settings: &QualitySettings) -> bool {
    settings.shared().valid()
}

/// A block of its own, as an exported block is read whole.
#[cfg_attr(feature = "bindings", uniffi::export)]
impl ViewerSession {
    /// Asks the host for `settings`; the filter applies in the viewer from the next frame.
    /// Toward a host that has not answered yet, or does not take quality settings, nothing
    /// is sent and the filter still applies. A change of anything but the filter is a new
    /// request, sent at once and then at most four times a second. Unless the session
    /// started with `forget_quality`, the settings are saved for the host.
    /// [`QualityError::Invalid`] for a value outside its range, and
    /// [`QualityError::Unavailable`] once the session is over.
    pub fn set_quality(&self, settings: QualitySettings) -> Result<(), QualityError> {
        self.guarded(Err(QualityError::Unavailable), |shared| {
            shared.set_quality(settings)
        })
    }

    /// Where quality stands now; [`SessionEvents::on_quality`](super::SessionEvents::on_quality)
    /// gives the same at each change.
    pub fn quality(&self) -> QualityStatus {
        let unknown = QualityStatus::unknown(QualitySettings::default());
        self.guarded(unknown, |shared| shared.quality_status())
    }

    /// Whether the quality panel is open: no notice is shown while it is, and one that is
    /// shown is withdrawn as it opens.
    pub fn quality_panel(&self, open: bool) {
        self.guarded((), |shared| shared.quality_panel(open));
    }

    /// Whether the pill is shown, as `on_toolbar` said: no notice is shown while it is. The
    /// shell calls it from `on_toolbar`.
    pub fn toolbar_shown(&self, shown: bool) {
        self.guarded((), |shared| shared.toolbar_shown(shown));
    }

    /// Dismisses the notice shown, for this session (its reason is not raised again) or for
    /// this host ("Don't show again for this host", saved with the host's settings until a
    /// reset), and withdraws it with `on_notice(None)`. A dismissal for the host is saved
    /// even when the notice was already withdrawn.
    pub fn dismiss_notice(&self, scope: NoticeScope) {
        self.guarded((), |shared| shared.dismiss_notice(scope));
    }
}

#[cfg(test)]
mod tests;
