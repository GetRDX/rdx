//! The words the app's two shells show that are not a state's sentence: the pill's path word,
//! a state card's buttons, what a clipboard action came to, the statistics rows, the names
//! of the modifier keys and the fixed words of the windows and menus.
//!
//! The sentences are `rdx_words::app`'s. What this module adds is the choice between them
//! that a shell would otherwise make for itself, so that the macOS and the Windows shell
//! cannot word one apart. The Windows shell reads the constants from `rdx-words` directly;
//! the generated Swift reads them from [`AppWords`] and the functions below.

use super::{
    AgentPill, AudioFailure, AudioState, CardAction, ClipboardDirection, ClipboardNotice,
    ClipboardStatus, DeviceGroup, GuestP2pStatus, GuestPath, GuestRoute, GuestStats, MicUiState,
    PathClass, PathWord, QualityChange, QualityCondition, QualityMode, QualityReason,
    QualitySettings, SessionStats, SoundPoint,
};
use rdx_devices::rows::Group;
use rdx_direct_media::VideoCodec;
use rdx_words::{agent, app, app_shell, audio, guest, mic, quality};

pub use rdx_words::app::{KeyboardKind, ModifierKey};

/// The one word the pill shows for the path.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn path_word(word: PathWord) -> String {
    match word {
        PathWord::Local => app::LOCAL,
        PathWord::Tailscale => app::TAILSCALE,
        PathWord::Relayed => app::RELAYED,
    }
    .to_owned()
}

/// A button of a state card.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn card_button_title(action: CardAction) -> String {
    match action {
        CardAction::Cancel => app::CANCEL,
        CardAction::TryAgain => app::TRY_AGAIN,
        CardAction::ForgetHostKey => app::CLEAR_SAVED_KEY,
        CardAction::Close => app::CLOSE,
    }
    .to_owned()
}

/// What a clipboard action came to. `direction` is None for the answer to a request for
/// access. The text itself is never in it.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn clipboard_outcome(status: ClipboardStatus, direction: Option<ClipboardDirection>) -> String {
    match (status, direction) {
        (ClipboardStatus::Success, Some(ClipboardDirection::Send)) => app::CLIPBOARD_SENT,
        (ClipboardStatus::Success, Some(ClipboardDirection::Receive)) => app::CLIPBOARD_RECEIVED,
        (ClipboardStatus::Success, None) => app::CLIPBOARD_ALLOWED,
        (ClipboardStatus::NoText, _) => app::CLIPBOARD_NO_TEXT,
        (ClipboardStatus::Denied, _) => app::CLIPBOARD_DENIED,
        (ClipboardStatus::SetupRequired, Some(ClipboardDirection::Receive)) => {
            app::CLIPBOARD_SETUP_REQUIRED_HOST
        }
        (ClipboardStatus::SetupRequired, _) => app::CLIPBOARD_SETUP_REQUIRED,
        (ClipboardStatus::TooLarge, _) => app::CLIPBOARD_TOO_LARGE,
        (ClipboardStatus::Expired, _) => app::CLIPBOARD_EXPIRED,
        (ClipboardStatus::Cancelled, _) => app::CLIPBOARD_CANCELLED,
        (ClipboardStatus::Failed, _) => app::CLIPBOARD_FAILED,
        (ClipboardStatus::Unknown, _) => app::CLIPBOARD_UNKNOWN,
        (ClipboardStatus::Unchanged, _) => app::CLIPBOARD_UNCHANGED,
    }
    .to_owned()
}

/// The rows of the guest statistics panel from a live [`GuestStats`] snapshot.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn guest_stat_rows(stats: GuestStats) -> Vec<StatRow> {
    let fixed = |value: f64, digits: usize| format!("{value:.digits$}");
    let picture = match (stats.width, stats.height) {
        (Some(width), Some(height)) => Some(app::stat_picture(width, height)),
        _ => None,
    };
    let rtt = stats.rtt_ms.map(|ms| {
        let rtt_word = app::stat_milliseconds(&ms.to_string());
        match stats.jitter_ms {
            Some(jit) => app::stat_round_trip_with_jitter(
                &rtt_word,
                &app::stat_milliseconds(&jit.to_string()),
            ),
            None => rtt_word,
        }
    });
    let host_target = {
        let mut parts = Vec::new();
        if let Some(kbps) = stats.host_target_kbps {
            parts.push(app::stat_megabits(&fixed(f64::from(kbps) / 1000.0, 1)));
        }
        if let Some(fps) = stats.host_target_fps {
            parts.push(app::stat_frames_per_second(&fps.to_string()));
        }
        if let Some(why) = stats.host_bottleneck.as_deref().filter(|w| *w != "none") {
            parts.push(why.to_owned());
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    };
    let rows = [
        (app::STAT_PATH, Some(guest_path_word(stats.path))),
        (app::STAT_PICTURE, picture),
        (
            app::STAT_PRESENTED,
            stats
                .fps
                .map(|rate| app::stat_frames_per_second(&fixed(rate, 1))),
        ),
        (
            app::STAT_BITRATE,
            stats
                .bitrate_mbps
                .map(|mbps| app::stat_megabits(&fixed(mbps, 2))),
        ),
        (app::STAT_ROUND_TRIP, rtt),
        (
            app::STAT_RECEIVE_TO_PRESENT,
            stats
                .decode_ms
                .map(|ms| app::stat_milliseconds(&fixed(ms, 1))),
        ),
        (app::CODEC, stats.codec),
        (app::STAT_HOST_TARGET, host_target),
        (app::STAT_LOSS_EVENTS, Some(stats.loss_events.to_string())),
    ];
    rows.into_iter()
        .map(|(label, value)| StatRow {
            label: label.to_owned(),
            value: value.unwrap_or_else(|| app::STAT_UNKNOWN.to_owned()),
        })
        .collect()
}

/// The label of a guest transport path (`Relayed`, `WebTransport`, `Direct (P2P)`).
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn guest_path_word(path: GuestPath) -> String {
    match path {
        GuestPath::RelayedTcp => app::RELAYED,
        GuestPath::WebTransport => app::PATH_WEBTRANSPORT,
        GuestPath::DirectP2pLan | GuestPath::DirectP2pWan => guest::DIRECT_P2P_STATUS_DIRECT,
    }
    .to_owned()
}
/// What a keys notice says.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn clipboard_notice(notice: ClipboardNotice) -> String {
    match notice {
        ClipboardNotice::PasteDropped => app::CLIPBOARD_PASTE_DROPPED,
        ClipboardNotice::PictureStays => app::CLIPBOARD_PICTURE_STAYS,
    }
    .to_owned()
}

/// The groups of the home list, as `rdx tui` says them.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn group_title(group: DeviceGroup) -> String {
    match group {
        DeviceGroup::Local => Group::Local,
        DeviceGroup::Tailscale => Group::Tailscale,
        DeviceGroup::NotResponding => Group::NotResponding,
        DeviceGroup::Offline => Group::Offline,
    }
    .title()
    .to_owned()
}

/// What a latched modifier key is called on the keyboard of this computer.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn modifier_name(keyboard: KeyboardKind, key: ModifierKey) -> String {
    app::modifier(keyboard, key).to_owned()
}

/// The title of a session window.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn window_title(name: String) -> String {
    app::window_title(&name)
}

/// The video's one accessibility element.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn remote_desktop_of(name: String) -> String {
    app::remote_desktop_of(&name)
}

/// The pairing sheet's sentence.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn enter_code(name: String) -> String {
    app::enter_code(&name)
}

/// The app menu's item that ends the app.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn quit_app(app_name: String) -> String {
    app::quit_app(&app_name)
}

/// The line on standard error when the instance could not be started.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn app_not_started(reason: String) -> String {
    app::not_started(&reason)
}

/// One row of the statistics panel.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatRow {
    pub label: String,
    pub value: String,
}

/// The codec's name in the statistics panel.
fn stat_codec(codec: VideoCodec) -> String {
    match codec {
        VideoCodec::H264 => app::CODEC_H264,
        VideoCodec::Hevc => app::CODEC_HEVC,
        VideoCodec::Hevc444 => app::CODEC_HEVC_444,
        VideoCodec::Av1 => app::CODEC_AV1,
    }
    .to_owned()
}

/// The codec's word in the `--stats` line, the one logs and journals use (`h264`, `hevc`,
/// `av1`).
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn codec_stats_word(codec: VideoCodec) -> String {
    codec.name().to_owned()
}

/// The rows of the statistics panel, from the numbers the core sampled. A number the core
/// does not have yet shows a dash.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn stat_rows(stats: SessionStats) -> Vec<StatRow> {
    let fixed = |value: f64, digits: usize| format!("{value:.digits$}");
    let milliseconds = |microseconds: Option<u32>| {
        microseconds.map(|us| app::stat_milliseconds(&fixed(f64::from(us) / 1000.0, 1)))
    };
    let picture = match (stats.encoded_width, stats.encoded_height) {
        (Some(width), Some(height)) => Some(app::stat_picture(width, height)),
        _ => None,
    };
    let capture = match (stats.host_capture_width, stats.host_capture_height) {
        (Some(width), Some(height)) => Some(app::stat_picture(width, height)),
        _ => None,
    };
    let rows = [
        (app::STAT_PICTURE, picture),
        (
            app::STAT_PRESENTED,
            stats
                .frames_presented_per_second
                .map(|rate| app::stat_frames_per_second(&fixed(rate, 1))),
        ),
        (
            app::STAT_BITRATE,
            stats
                .bitrate_received_bps
                .map(|bps| app::stat_megabits(&fixed(bps as f64 / 1_000_000.0, 2))),
        ),
        (app::STAT_ROUND_TRIP, milliseconds(stats.rtt_us)),
        (
            app::STAT_RECEIVE_TO_PRESENT,
            milliseconds(stats.receive_to_present_us),
        ),
        (app::STAT_LOSS_EVENTS, Some(stats.loss_events.to_string())),
        (app::STAT_DATAGRAM, stats.datagram_size.map(app::stat_bytes)),
        (app::STAT_PATH, stats.selected_path.map(path_class_name)),
        (app::CODEC, stats.codec.map(stat_codec)),
        (
            quality::STAT_LOSS,
            stats
                .loss_fraction
                .map(|fraction| quality::stat_percent(&fixed(fraction * 100.0, 1))),
        ),
        (
            quality::STAT_NOT_PRESENTED,
            stats
                .frames_decoded_not_presented
                .map(|count| count.to_string()),
        ),
        (
            quality::STAT_HOST_TARGET,
            stats
                .host_target_bitrate_bps
                .map(|bps| app::stat_megabits(&fixed(bps as f64 / 1_000_000.0, 2))),
        ),
        (
            quality::STAT_FRAME_RATE_CAP,
            stats
                .host_fps_cap
                .map(|cap| app::stat_frames_per_second(&cap.to_string())),
        ),
        (quality::STAT_CAPTURE, capture),
        (
            quality::STAT_MAX_QP,
            stats.host_max_qp.map(|qp| qp.to_string()),
        ),
        (quality::STAT_PICTURE_DELAY, picture_delay(&stats)),
        (
            quality::STAT_CONDITION,
            stats.quality_condition.map(condition_word),
        ),
        (quality::STAT_LAST_CHANGE, last_change(&stats)),
    ];
    let sound = sound_rows(&stats).into_iter().flatten();
    let microphone = mic_rows(&stats).into_iter().flatten();
    rows.into_iter()
        .chain(sound)
        .chain(microphone)
        .map(|(label, value)| StatRow {
            label: label.to_owned(),
            value: value.unwrap_or_else(|| app::STAT_UNKNOWN.to_owned()),
        })
        .collect()
}

/// The rows of a session's microphone forwarding, after sound; none in a session without
/// `microphone`.
fn mic_rows(stats: &SessionStats) -> Option<[(&'static str, Option<String>); 3]> {
    let packets = stats.mic_packets_sent?;
    let bitrate = stats
        .mic_bitrate_sent_bps
        .map(|bps| mic::stat_kilobits(&format!("{:.1}", bps as f64 / 1_000.0)));
    let aec = stats.mic_aec_active.map(|active| {
        if active {
            mic::STAT_MIC_AEC_ACTIVE
        } else {
            mic::STAT_MIC_AEC_OFF
        }
        .to_owned()
    });
    Some([
        (mic::STAT_MIC_PACKETS, Some(packets.to_string())),
        (mic::STAT_MIC_BITRATE, bitrate),
        (mic::STAT_MIC_AEC, aec),
    ])
}

/// The rows of a session's sound, after the others; none in a session without sound.
fn sound_rows(stats: &SessionStats) -> Option<[(&'static str, Option<String>); 12]> {
    let packets = stats.audio_packets_received?;
    let milliseconds = |us: u32| app::stat_milliseconds(&format!("{:.1}", f64::from(us) / 1000.0));
    let count = |count: Option<u64>| count.map(|count| count.to_string());
    let buffer = match (stats.audio_current_delay_us, stats.audio_target_delay_us) {
        (Some(current), Some(target)) => Some(audio::stat_buffer(
            &milliseconds(current),
            &milliseconds(target),
        )),
        _ => None,
    };
    let playout = stats.audio_capture_to_playout_us.map(|us| {
        match stats.audio_capture_to_playout_clock_error_us {
            Some(error) => quality::stat_delay_with_error(&milliseconds(us), &milliseconds(error)),
            None => milliseconds(us),
        }
    });
    let offset = stats
        .audio_video_offset_us
        .map(|us| app::stat_milliseconds(&format!("{:.1}", f64::from(us) / 1000.0)));
    let point = stats.audio_point.map(|point| match point {
        SoundPoint::Full => audio::POINT_FULL.to_owned(),
        SoundPoint::Reduced => audio::POINT_REDUCED.to_owned(),
        SoundPoint::Paused => audio::POINT_PAUSED.to_owned(),
    });
    Some([
        (audio::STAT_AUDIO_PACKETS, Some(packets.to_string())),
        (audio::STAT_AUDIO_LOST, count(stats.audio_packets_lost)),
        (
            audio::STAT_AUDIO_RECOVERED,
            count(stats.audio_packets_recovered),
        ),
        (audio::STAT_AUDIO_LATE, count(stats.audio_packets_late)),
        (
            audio::STAT_AUDIO_CONCEALED,
            stats
                .audio_concealed_ms
                .map(|ms| app::stat_milliseconds(&ms.to_string())),
        ),
        (audio::STAT_AUDIO_UNDERRUNS, count(stats.audio_underruns)),
        (audio::STAT_AUDIO_SLIPS, count(stats.audio_slips)),
        (audio::STAT_AUDIO_BUFFER, buffer),
        (audio::STAT_AUDIO_CAPTURE_TO_PLAYOUT, playout),
        (audio::STAT_AUDIO_VIDEO_OFFSET, offset),
        (
            audio::STAT_AUDIO_BITRATE,
            stats
                .audio_bitrate_received_bps
                .map(|bps| app::stat_megabits(&format!("{:.2}", bps as f64 / 1_000_000.0))),
        ),
        (audio::STAT_AUDIO_POINT, point),
    ])
}

/// "12.3 ms ± 1.5 ms": the median delay and the bound on the clock error it was measured
/// with. Without the bound it is the delay alone; the delay is unsigned, and a negative one
/// within that bound was clamped to 0 when it was measured.
fn picture_delay(stats: &SessionStats) -> Option<String> {
    let milliseconds = |us: u32| app::stat_milliseconds(&format!("{:.1}", f64::from(us) / 1000.0));
    let delay = milliseconds(stats.picture_delay_us?);
    Some(match stats.picture_delay_clock_error_us {
        Some(error) => quality::stat_delay_with_error(&delay, &milliseconds(error)),
        None => delay,
    })
}

/// "size down, loss, 12 s ago": the last change, then its reason and how long ago, each
/// only where the host said it.
fn last_change(stats: &SessionStats) -> Option<String> {
    let change = stats.quality_last_change?;
    let mut parts = vec![change_word(change)];
    if let Some(reason) = stats
        .quality_last_reason
        .filter(|reason| *reason != QualityReason::NoReason)
    {
        parts.push(reason_word(reason));
    }
    // A host that has changed nothing still sends an age, which belongs to no change.
    let age = stats
        .quality_last_change_age_ms
        .filter(|_| change != QualityChange::NoChange);
    if let Some(age_ms) = age {
        parts.push(quality::stat_age(age_ms / 1000));
    }
    Some(parts.join(", "))
}

fn path_class_name(path: PathClass) -> String {
    match path {
        PathClass::Wired => app::PATH_WIRED,
        PathClass::Wifi => app::PATH_WIFI,
        PathClass::Tailscale => app::PATH_TAILSCALE,
        PathClass::Other => app::PATH_OTHER,
    }
    .to_owned()
}

/// The fixed words of the windows and menus, for a shell that cannot read `rdx-words`
/// directly (the generated Swift). A field is the constant of `rdx_words::app` with the
/// same name.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppWords {
    pub automatic_quality: String,
    pub host_draws_its_own_cursor: String,
    pub copy_diagnostics: String,
    pub diagnostics_copied: String,
    pub fit_to_remote_screen: String,
    pub close: String,
    pub latched_modifiers_heading: String,
    pub admitted_host: String,
    pub admitted_title: String,
    pub search: String,
    pub pair: String,
    pub cancel: String,
    pub hint_mark: String,
    pub code_placeholder: String,
    pub addresses: String,
    pub settings_title: String,
    pub device_list_unavailable: String,
    pub pairing_not_started: String,
    pub settings_not_saved: String,
    pub bitrate_ceiling_hosts_own: String,
    pub frame_rate_cap: String,
    pub frame_rate_cap_note: String,
    pub codec: String,
    pub codec_note: String,
    pub system_shortcuts: String,
    pub system_shortcuts_note: String,
    pub shortcut_keys: String,
    pub shortcut_keys_note: String,
    pub session_window: String,
    pub session_window_note: String,
    pub audio_delay: String,
    pub audio_delay_note: String,
    pub reconnect_for: String,
    pub reconnect_for_note: String,
    pub name_sharing: String,
    pub name_sharing_note: String,
    pub default_quality: String,
    pub default_quality_note: String,
    pub menu_settings: String,
    pub menu_edit: String,
    pub menu_cut: String,
    pub menu_copy: String,
    pub menu_paste: String,
    pub menu_select_all: String,
    pub menu_window: String,
    pub menu_minimize: String,
    pub menu_enter_full_screen: String,
    pub menu_exit_full_screen: String,
    /// What a statistics row says for a number the core does not have.
    pub stat_unknown: String,
    pub clipboard_sync: String,
    pub clipboard_sync_note: String,
    pub clipboard_sync_off: String,
    pub clipboard_sync_receive_only: String,
    pub clipboard_sync_receive_only_note: String,
    pub clipboard_sync_bidirectional: String,
    pub clipboard_sync_bidirectional_note: String,
    pub paste_to_remote: String,
    /// The command that opens a guest link from the clipboard; `rdx_words::guest`'s word for it.
    pub paste_guest_link: String,
    /// The hint of a session control that opens a list of options; `rdx_words::app_shell`'s.
    pub shows_options: String,
}

#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn app_words() -> AppWords {
    let own = str::to_owned;
    AppWords {
        automatic_quality: own(app::AUTOMATIC_QUALITY),
        host_draws_its_own_cursor: own(app::HOST_DRAWS_ITS_OWN_CURSOR),
        copy_diagnostics: own(app::COPY_DIAGNOSTICS),
        diagnostics_copied: own(app::DIAGNOSTICS_COPIED),
        fit_to_remote_screen: own(app::FIT_TO_REMOTE_SCREEN),
        close: own(app::CLOSE),
        latched_modifiers_heading: own(app::LATCHED_MODIFIERS_HEADING),
        admitted_host: own(app::ADMITTED_HOST),
        admitted_title: app::window_title(app::ADMITTED_NAME),
        search: own(app::SEARCH),
        pair: own(app::PAIR),
        cancel: own(app::CANCEL),
        hint_mark: own(app::HINT_MARK),
        code_placeholder: own(app::CODE_PLACEHOLDER),
        addresses: own(app::ADDRESSES),
        settings_title: own(app::SETTINGS_TITLE),
        device_list_unavailable: own(app::DEVICE_LIST_UNAVAILABLE),
        pairing_not_started: own(app::PAIRING_NOT_STARTED),
        settings_not_saved: own(app::SETTINGS_NOT_SAVED),
        bitrate_ceiling_hosts_own: own(app::BITRATE_CEILING_HOSTS_OWN),
        frame_rate_cap: own(app::FRAME_RATE_CAP),
        frame_rate_cap_note: own(app::FRAME_RATE_CAP_NOTE),
        codec: own(app::CODEC),
        codec_note: own(app::CODEC_NOTE),
        system_shortcuts: own(app::SYSTEM_SHORTCUTS),
        system_shortcuts_note: own(app::SYSTEM_SHORTCUTS_NOTE),
        shortcut_keys: own(app::SHORTCUT_KEYS),
        shortcut_keys_note: own(app::SHORTCUT_KEYS_NOTE),
        session_window: own(app::SESSION_WINDOW),
        session_window_note: own(app::SESSION_WINDOW_NOTE),
        audio_delay: own(app::AUDIO_DELAY),
        audio_delay_note: own(app::AUDIO_DELAY_NOTE),
        reconnect_for: own(app::RECONNECT_FOR),
        reconnect_for_note: own(app::RECONNECT_FOR_NOTE),
        name_sharing: own(app::NAME_SHARING),
        name_sharing_note: own(app::NAME_SHARING_NOTE),
        default_quality: own(app::DEFAULT_QUALITY),
        default_quality_note: own(app::DEFAULT_QUALITY_NOTE),
        menu_settings: own(app::MENU_SETTINGS),
        menu_edit: own(app::MENU_EDIT),
        menu_cut: own(app::MENU_CUT),
        menu_copy: own(app::MENU_COPY),
        menu_paste: own(app::MENU_PASTE),
        menu_select_all: own(app::MENU_SELECT_ALL),
        menu_window: own(app::MENU_WINDOW),
        menu_minimize: own(app::MENU_MINIMIZE),
        menu_enter_full_screen: own(app::MENU_ENTER_FULL_SCREEN),
        menu_exit_full_screen: own(app::MENU_EXIT_FULL_SCREEN),
        stat_unknown: own(app::STAT_UNKNOWN),
        clipboard_sync: own(app::CLIPBOARD_SYNC),
        clipboard_sync_note: own(app::CLIPBOARD_SYNC_NOTE),
        clipboard_sync_off: own(app::CLIPBOARD_SYNC_OFF),
        clipboard_sync_receive_only: own(app::CLIPBOARD_SYNC_RECEIVE_ONLY),
        clipboard_sync_receive_only_note: own(app::CLIPBOARD_SYNC_RECEIVE_ONLY_NOTE),
        clipboard_sync_bidirectional: own(app::CLIPBOARD_SYNC_BIDIRECTIONAL),
        clipboard_sync_bidirectional_note: own(app::CLIPBOARD_SYNC_BIDIRECTIONAL_NOTE),
        paste_to_remote: own(app::PASTE_TO_REMOTE),
        paste_guest_link: own(guest::PASTE_GUEST_LINK),
        shows_options: own(app_shell::SHOWS_OPTIONS),
    }
}

/// The fixed words of quality controls, for a shell that cannot read `rdx-words` directly
/// (the generated Swift). A field is the constant of `rdx_words::quality` with the same
/// name; the notice's sentences are [`notice_sentence`]'s.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityWords {
    pub applying: String,
    pub current_output: String,
    pub enforced_frame_limit: String,
    pub target_bitrate: String,
    pub unavailable: String,
    pub switch_to_auto: String,
    pub open_quality_settings: String,
    pub dont_show_again_for_this_host: String,
    pub mode_auto: String,
    pub mode_manual: String,
    pub priority_performance: String,
    pub priority_balanced: String,
    pub priority_quality: String,
    pub priority_leaning_performance: String,
    pub priority_leaning_quality: String,
    pub preset_native: String,
    pub preset_sharp_text: String,
    pub preset_smooth_motion: String,
    pub preset_low_bandwidth: String,
    pub filter_auto: String,
    pub filter_bilinear: String,
    pub filter_sharp: String,
    pub reduce_sound: String,
    pub sound_reduced: String,
    pub host_unsupported: String,
    pub priority: String,
    pub resolution: String,
    pub frame_rate: String,
    pub bitrate: String,
    pub filter: String,
    pub no_limit: String,
    pub on: String,
    pub off: String,
    /// A condition, change or reason by a number this version does not know.
    pub other: String,
}

#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn quality_words() -> QualityWords {
    let own = str::to_owned;
    QualityWords {
        applying: own(quality::APPLYING),
        current_output: own(quality::CURRENT_OUTPUT),
        enforced_frame_limit: own(quality::ENFORCED_FRAME_LIMIT),
        target_bitrate: own(quality::TARGET_BITRATE),
        unavailable: own(quality::UNAVAILABLE),
        switch_to_auto: own(quality::SWITCH_TO_AUTO),
        open_quality_settings: own(quality::OPEN_QUALITY_SETTINGS),
        dont_show_again_for_this_host: own(quality::DONT_SHOW_AGAIN_FOR_THIS_HOST),
        mode_auto: own(quality::MODE_AUTO),
        mode_manual: own(quality::MODE_MANUAL),
        priority_performance: own(quality::PRIORITY_PERFORMANCE),
        priority_balanced: own(quality::PRIORITY_BALANCED),
        priority_quality: own(quality::PRIORITY_QUALITY),
        priority_leaning_performance: own(quality::PRIORITY_LEANING_PERFORMANCE),
        priority_leaning_quality: own(quality::PRIORITY_LEANING_QUALITY),
        preset_native: own(quality::PRESET_NATIVE),
        preset_sharp_text: own(quality::PRESET_SHARP_TEXT),
        preset_smooth_motion: own(quality::PRESET_SMOOTH_MOTION),
        preset_low_bandwidth: own(quality::PRESET_LOW_BANDWIDTH),
        filter_auto: own(quality::FILTER_AUTO),
        filter_bilinear: own(quality::FILTER_BILINEAR),
        filter_sharp: own(quality::FILTER_SHARP),
        reduce_sound: own(quality::REDUCE_SOUND),
        sound_reduced: own(quality::SOUND_REDUCED),
        host_unsupported: own(quality::HOST_UNSUPPORTED),
        priority: own(quality::QUALITY_PRIORITY),
        resolution: own(quality::QUALITY_RESOLUTION),
        frame_rate: own(quality::QUALITY_FRAME_RATE),
        bitrate: own(quality::QUALITY_BITRATE),
        filter: own(quality::QUALITY_FILTER),
        no_limit: own(quality::QUALITY_NO_LIMIT),
        on: own(quality::QUALITY_ON),
        off: own(quality::QUALITY_OFF),
        other: own(quality::OTHER),
    }
}

/// The fixed words of the Sound control's popover, for a shell that cannot read `rdx-words`
/// directly (the generated Swift). A field is the constant of `rdx_words::audio` with the
/// same name; the control's own label is [`super::pill_label`]'s and the line under it
/// [`sound_note`]'s.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundWords {
    pub mute: String,
    pub volume: String,
}

#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn sound_words() -> SoundWords {
    SoundWords {
        mute: audio::MUTE.to_owned(),
        volume: audio::VOLUME.to_owned(),
    }
}

/// The fixed GUI-safe words of microphone forwarding, sourced 100% from `rdx_words::mic::*`
/// (zero CLI commands or terminal flags). Exported via UniFFI for Swift macOS and available
/// directly to `rdx-phone` on iOS and desktop shells.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicrophoneWords {
    pub microphone: String,
    pub mic_on: String,
    pub mic_off: String,
    pub mic_muted: String,
    pub mic_live: String,
    pub mic_mode: String,
    pub hold_to_talk: String,
    pub continuous: String,
    pub input_device: String,
    pub default_input: String,
    pub noise_suppression: String,
    pub noise_suppression_note: String,
    pub keep_airpods_stereo: String,
    pub keep_airpods_stereo_note: String,
    pub hands_free: String,
    pub hands_free_note: String,
    pub skydive_talk: String,
    pub skydive_toggle: String,
    pub skydive_stop: String,
    pub permission_denied: String,
    pub no_input_device: String,
    pub host_driver_missing: String,
    pub driver_missing_local: String,
    pub host_unsupported: String,
    pub host_disabled: String,
    pub guest_disallowed: String,
    pub driver_error: String,
    pub paused_for_connection: String,
    pub bluetooth_hfp_note: String,
    pub turned_off_reconnect: String,
    pub turned_off_interrupted: String,
    pub aec_unavailable_note: String,
    pub voice_isolation_note: String,
    pub host_mic_setting: String,
    pub host_mic_setting_note: String,
    pub host_mic_install_button: String,
    pub host_mic_uninstall_button: String,
    pub host_mic_installing: String,
    pub host_mic_uninstalling: String,
    pub host_mic_restart_needed: String,
    pub host_mic_turning_on: String,
    pub host_mic_turning_off: String,
    pub host_mic_turn_on_failed: String,
    pub host_mic_turn_off_failed: String,
    pub host_menu_mic_live: String,
}

#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn microphone_words() -> MicrophoneWords {
    let own = str::to_owned;
    MicrophoneWords {
        microphone: own(mic::MICROPHONE),
        mic_on: own(mic::MIC_ON),
        mic_off: own(mic::MIC_OFF),
        mic_muted: own(mic::MIC_MUTED),
        mic_live: own(mic::MIC_LIVE),
        mic_mode: own(mic::MIC_MODE),
        hold_to_talk: own(mic::MIC_HOLD_TO_TALK),
        continuous: own(mic::MIC_CONTINUOUS),
        input_device: own(mic::MIC_INPUT_DEVICE),
        default_input: own(mic::MIC_DEFAULT_INPUT),
        noise_suppression: own(mic::MIC_NOISE_SUPPRESSION),
        noise_suppression_note: own(mic::MIC_NOISE_SUPPRESSION_NOTE),
        keep_airpods_stereo: own(mic::MIC_KEEP_AIRPODS_STEREO),
        keep_airpods_stereo_note: own(mic::MIC_KEEP_AIRPODS_STEREO_NOTE),
        hands_free: own(mic::MIC_HANDS_FREE),
        hands_free_note: own(mic::MIC_HANDS_FREE_NOTE),
        skydive_talk: own(mic::MIC_SKYDIVE_TALK),
        skydive_toggle: own(mic::MIC_SKYDIVE_TOGGLE),
        skydive_stop: own(mic::MIC_SKYDIVE_STOP),
        permission_denied: own(mic::MIC_PERMISSION_DENIED),
        no_input_device: own(mic::MIC_NO_INPUT_DEVICE),
        host_driver_missing: own(mic::MIC_HOST_DRIVER_MISSING),
        driver_missing_local: own(mic::MIC_DRIVER_MISSING_LOCAL),
        host_unsupported: own(mic::MIC_HOST_UNSUPPORTED),
        host_disabled: own(mic::MIC_HOST_DISABLED),
        guest_disallowed: own(mic::MIC_GUEST_DISALLOWED),
        driver_error: own(mic::MIC_DRIVER_ERROR),
        paused_for_connection: own(mic::MIC_PAUSED_FOR_CONNECTION),
        bluetooth_hfp_note: own(mic::MIC_BLUETOOTH_HFP_NOTE),
        turned_off_reconnect: own(mic::MIC_TURNED_OFF_RECONNECT),
        turned_off_interrupted: own(mic::MIC_TURNED_OFF_INTERRUPTED),
        aec_unavailable_note: own(mic::MIC_AEC_UNAVAILABLE_NOTE),
        voice_isolation_note: own(mic::MIC_VOICE_ISOLATION_NOTE),
        host_mic_setting: own(mic::HOST_MIC_SETTING),
        host_mic_setting_note: own(mic::HOST_MIC_SETTING_NOTE),
        host_mic_install_button: own(mic::HOST_MIC_INSTALL_BUTTON),
        host_mic_uninstall_button: own(mic::HOST_MIC_UNINSTALL_BUTTON),
        host_mic_installing: own(mic::HOST_MIC_INSTALLING),
        host_mic_uninstalling: own(mic::HOST_MIC_UNINSTALLING),
        host_mic_restart_needed: own(mic::HOST_MIC_RESTART_NEEDED),
        host_mic_turning_on: own(mic::HOST_MIC_TURNING_ON),
        host_mic_turning_off: own(mic::HOST_MIC_TURNING_OFF),
        host_mic_turn_on_failed: own(mic::HOST_MIC_TURN_ON_FAILED),
        host_mic_turn_off_failed: own(mic::HOST_MIC_TURN_OFF_FAILED),
        host_menu_mic_live: own(mic::HOST_MENU_MIC_LIVE),
    }
}

/// The note line the Microphone popover displays for `state`, sourced 100% from
/// `rdx_words::mic::*`. Returns `None` when the microphone is simply off, starting, live, or
/// unsupported.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn mic_note(state: MicUiState) -> Option<String> {
    let note = match state {
        MicUiState::HostOff => mic::MIC_HOST_DISABLED,
        MicUiState::DriverMissing => mic::MIC_HOST_DRIVER_MISSING,
        MicUiState::DriverError => mic::MIC_DRIVER_ERROR,
        MicUiState::Paused => mic::MIC_PAUSED_FOR_CONNECTION,
        MicUiState::Disallowed => mic::MIC_GUEST_DISALLOWED,
        MicUiState::PermissionDenied => mic::MIC_PERMISSION_DENIED,
        MicUiState::NoInputDevice => mic::MIC_NO_INPUT_DEVICE,
        MicUiState::TurnedOffReconnect => mic::MIC_TURNED_OFF_RECONNECT,
        MicUiState::TurnedOffInterrupted => mic::MIC_TURNED_OFF_INTERRUPTED,
        MicUiState::Unavailable | MicUiState::Off | MicUiState::Starting | MicUiState::Active => {
            return None;
        }
    };
    Some(note.to_owned())
}

/// Host-named setup remediation when the remote host has no virtual microphone driver installed.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn mic_host_driver_missing_on(host: String) -> String {
    mic::host_driver_missing_on(&host)
}

/// The fixed words of the guest Direct P2P controls and notices, for a shell that cannot read
/// `rdx-words` directly (the generated Swift). Each field is its constant in `rdx_words::guest`
/// or `rdx_words::app`.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestP2pWords {
    pub direct_p2p: String,
    pub relayed: String,
    pub title: String,
    pub notice: String,
    pub try_direct: String,
    pub save_for_later: String,
    pub revert_to_relayed: String,
    pub connecting: String,
    pub unavailable: String,
    pub host_setting_label: String,
    pub host_setting_note: String,
    pub status_direct: String,
    pub status_relayed: String,
    pub status_waiting_host: String,
    pub status_host_off: String,
    pub status_connecting: String,
    pub status_unavailable: String,
    pub enable: String,
    pub turn_off: String,
    pub stay_relayed: String,
    pub allow_once: String,
    pub allow_and_save: String,
    pub disclosure_body: String,
}

#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn guest_p2p_words() -> GuestP2pWords {
    let own = str::to_owned;
    GuestP2pWords {
        direct_p2p: own(app::DIRECT_P2P),
        relayed: own(app::RELAYED),
        title: own(guest::DIRECT_P2P_TITLE),
        notice: own(guest::DIRECT_P2P_NOTICE),
        try_direct: own(guest::DIRECT_P2P_TRY),
        save_for_later: own(guest::DIRECT_P2P_SAVE),
        revert_to_relayed: own(guest::DIRECT_P2P_REVERT),
        connecting: own(guest::DIRECT_P2P_CONNECTING),
        unavailable: own(guest::DIRECT_P2P_UNAVAILABLE),
        host_setting_label: own(guest::DIRECT_P2P_HOST_SETTING_LABEL),
        host_setting_note: own(guest::DIRECT_P2P_HOST_SETTING_NOTE),
        status_direct: own(guest::DIRECT_P2P_STATUS_DIRECT),
        status_relayed: own(guest::DIRECT_P2P_STATUS_RELAYED),
        status_waiting_host: own(guest::DIRECT_P2P_STATUS_WAITING_HOST),
        status_host_off: own(guest::DIRECT_P2P_STATUS_HOST_OFF),
        status_connecting: own(guest::DIRECT_P2P_STATUS_CONNECTING),
        status_unavailable: own(guest::DIRECT_P2P_STATUS_UNAVAILABLE),
        enable: own(guest::DIRECT_P2P_ENABLE),
        turn_off: own(guest::DIRECT_P2P_TURN_OFF),
        stay_relayed: own(guest::DIRECT_P2P_STAY_RELAYED),
        allow_once: own(guest::DIRECT_P2P_ALLOW_ONCE),
        allow_and_save: own(guest::DIRECT_P2P_ALLOW_AND_SAVE),
        disclosure_body: own(guest::DIRECT_P2P_DISCLOSURE_BODY),
    }
}

/// The honest status pill label shown for a guest Direct P2P negotiation state.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn guest_p2p_status_word(status: GuestP2pStatus) -> String {
    match status {
        GuestP2pStatus::UnsupportedByHost
        | GuestP2pStatus::Off
        | GuestP2pStatus::WaitingForGuest => guest::DIRECT_P2P_STATUS_RELAYED.to_owned(),
        GuestP2pStatus::WaitingForHost => guest::DIRECT_P2P_STATUS_WAITING_HOST.to_owned(),
        GuestP2pStatus::HostOff => {
            guest::direct_p2p_relayed_status(guest::DIRECT_P2P_STATUS_HOST_OFF)
        }
        GuestP2pStatus::Connecting => guest::DIRECT_P2P_STATUS_CONNECTING.to_owned(),
        GuestP2pStatus::Direct => guest::DIRECT_P2P_STATUS_DIRECT.to_owned(),
        GuestP2pStatus::Unavailable => {
            guest::direct_p2p_relayed_status(guest::DIRECT_P2P_STATUS_UNAVAILABLE)
        }
    }
}

/// The route label shown in a guest session for `route`.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn guest_route_word(route: GuestRoute) -> String {
    match route {
        GuestRoute::Relayed => app::RELAYED,
        GuestRoute::ConnectingDirect => guest::DIRECT_P2P_CONNECTING,
        GuestRoute::Direct => app::DIRECT_P2P,
    }
    .to_owned()
}

/// What the pill's agent control shows for where the agent stands: `text` says what the
/// agent is doing and `action` names the one press that undoes it (Stop detaches it,
/// Resume hands the window back). The constants are `rdx_words::agent`'s.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPillWords {
    pub text: String,
    pub action: String,
}

#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn agent_pill_words(state: AgentPill) -> AgentPillWords {
    let (text, action) = match state {
        AgentPill::Controlling => (agent::AGENT_CONTROLLING, agent::AGENT_STOP),
        AgentPill::Paused => (agent::AGENT_PAUSED, agent::AGENT_RESUME),
    };
    AgentPillWords {
        text: text.to_owned(),
        action: action.to_owned(),
    }
}

/// The line the Sound popover says of where the session's sound stands: why nothing
/// plays, where the host's silence is not the reason. None while sound plays or the host is
/// silent, and in a session without sound.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn sound_note(state: AudioState) -> Option<String> {
    let note = match state {
        AudioState::HostOff => audio::HOST_TURNED_SOUND_OFF,
        AudioState::HostPaused => audio::SOUND_PAUSED_FOR_CONNECTION,
        AudioState::NoOutput
        | AudioState::Failed {
            reason: AudioFailure::Output,
        } => audio::NO_SOUND_OUTPUT,
        AudioState::Failed {
            reason: AudioFailure::Decoder,
        } => audio::SOUND_STOPPED,
        AudioState::Unavailable | AudioState::Idle | AudioState::Playing => return None,
    };
    Some(note.to_owned())
}

/// The scale slider's value ([`rdx_words::quality::quality_percent`]).
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn quality_percent(percent: u32) -> String {
    quality::quality_percent(percent)
}

/// A frame-rate limit ([`rdx_words::quality::quality_fps`]).
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn quality_fps(fps: u32) -> String {
    quality::quality_fps(fps)
}

/// A bitrate limit given in kilobits a second, said in megabits
/// ([`rdx_words::quality::quality_mbps`]).
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn quality_mbps(kbps: u32) -> String {
    quality::quality_mbps(kbps)
}

/// The poor-connection notice's sentence for its reason; None for a condition no notice is
/// raised for (`good`, `metered` and a number this version does not know).
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn notice_sentence(reason: QualityCondition) -> Option<String> {
    let sentence = match reason {
        QualityCondition::BandwidthLimited => quality::NOTICE_BANDWIDTH_LIMITED,
        QualityCondition::Lossy => quality::NOTICE_LOSSY,
        QualityCondition::HighJitter => quality::NOTICE_HIGH_JITTER,
        QualityCondition::Relayed => quality::NOTICE_RELAYED,
        QualityCondition::HostBusy => quality::NOTICE_HOST_BUSY,
        QualityCondition::ViewerBusy => quality::NOTICE_VIEWER_BUSY,
        QualityCondition::Good | QualityCondition::Metered | QualityCondition::Other(_) => {
            return None
        }
    };
    Some(sentence.to_owned())
}

/// What the host's policy found, as the statistics say it.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn condition_word(condition: QualityCondition) -> String {
    use QualityCondition as C;
    let number = match condition {
        C::Good => 0,
        C::BandwidthLimited => 1,
        C::Lossy => 2,
        C::HighJitter => 3,
        C::Relayed => 4,
        C::HostBusy => 5,
        C::ViewerBusy => 6,
        C::Metered => 7,
        C::Other(_) => return quality::OTHER.to_owned(),
    };
    quality::condition_word(number).to_owned()
}

/// What the host's policy last changed, as the statistics say it.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn change_word(change: QualityChange) -> String {
    use QualityChange as C;
    let number = match change {
        C::NoChange => 0,
        C::SizeDown => 1,
        C::SizeUp => 2,
        C::FpsDown => 3,
        C::FpsUp => 4,
        C::Sharper => 5,
        C::Softer => 6,
        C::CeilingDown => 7,
        C::CeilingUp => 8,
        C::Other(_) => return quality::OTHER.to_owned(),
    };
    quality::change_word(number).to_owned()
}

/// Why the host's policy last changed something, as the statistics say it.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn reason_word(reason: QualityReason) -> String {
    use QualityReason as R;
    let number = match reason {
        R::NoReason => 0,
        R::Requested => 1,
        R::Window => 2,
        R::Bandwidth => 3,
        R::Loss => 4,
        R::Relay => 5,
        R::EncoderSlow => 6,
        R::DecoderSlow => 7,
        R::DisplayRate => 8,
        R::Metered => 9,
        R::Recovered => 10,
        R::ProbeFailed => 11,
        R::HostLimit => 12,
        R::Other(_) => return quality::OTHER.to_owned(),
    };
    quality::reason_word(number).to_owned()
}

/// The one line `rdx quality` says of these settings (`rdx_words::quality::quality_summary`).
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn quality_summary(settings: QualitySettings) -> String {
    quality::quality_summary(
        settings.mode == QualityMode::Manual,
        settings.priority,
        settings.scale_permille,
        settings.max_fps,
        settings.max_bitrate_kbps,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The facade's enums name the wire's values by word, in their own order: each table's
    /// ends land on the right word, and a number this version does not know says "other".
    #[test]
    fn quality_words_follow_the_wire_order_and_say_other_for_an_unknown_number() {
        assert_eq!(condition_word(QualityCondition::Good), "good");
        assert_eq!(condition_word(QualityCondition::Metered), "metered");
        assert_eq!(condition_word(QualityCondition::Other(200)), "other");
        assert_eq!(change_word(QualityChange::NoChange), "none");
        assert_eq!(change_word(QualityChange::CeilingUp), "ceiling up");
        assert_eq!(change_word(QualityChange::Other(200)), "other");
        assert_eq!(reason_word(QualityReason::NoReason), "none");
        assert_eq!(reason_word(QualityReason::HostLimit), "host limit");
        assert_eq!(reason_word(QualityReason::Other(200)), "other");
    }

    /// The agent's control offers what undoes where the agent stands: Stop while it acts,
    /// Resume once the owner paused it, and a screen reader hears both words.
    #[test]
    fn the_agent_control_offers_stop_while_the_agent_acts_and_resume_once_paused() {
        let said = |state| {
            let words = agent_pill_words(state);
            (words.text, words.action)
        };
        let controlling = said(AgentPill::Controlling);
        assert_eq!(controlling, ("Agent controlling".into(), "Stop".into()));
        assert_eq!(said(AgentPill::Paused), ("Paused".into(), "Resume".into()));
        let spoken = |is_on| super::super::pill_label(super::super::PillControl::Agent, is_on);
        assert_eq!(spoken(true).as_deref(), Some("Agent controlling, Stop"));
        assert_eq!(spoken(false).as_deref(), Some("Paused, Resume"));
    }

    /// The same words say different things by direction, and an access answer has none.
    #[test]
    fn a_clipboard_success_says_which_way_the_text_went_and_the_rest_ignore_direction() {
        let said = |status, direction| clipboard_outcome(status, direction);
        assert_eq!(
            said(ClipboardStatus::Success, Some(ClipboardDirection::Send)),
            "Clipboard sent."
        );
        assert_eq!(
            said(ClipboardStatus::Success, Some(ClipboardDirection::Receive)),
            "Clipboard received."
        );
        assert_eq!(
            said(ClipboardStatus::Success, None),
            "Clipboard access is allowed."
        );
        for direction in [
            None,
            Some(ClipboardDirection::Send),
            Some(ClipboardDirection::Receive),
        ] {
            assert_eq!(
                said(ClipboardStatus::Denied, direction),
                "Clipboard access was denied."
            );
        }
        assert_eq!(
            said(
                ClipboardStatus::SetupRequired,
                Some(ClipboardDirection::Send)
            ),
            app::CLIPBOARD_SETUP_REQUIRED
        );
        assert_eq!(
            said(
                ClipboardStatus::SetupRequired,
                Some(ClipboardDirection::Receive)
            ),
            app::CLIPBOARD_SETUP_REQUIRED_HOST
        );
        assert_eq!(
            guest_p2p_status_word(GuestP2pStatus::HostOff),
            guest::direct_p2p_relayed_status(guest::DIRECT_P2P_STATUS_HOST_OFF)
        );
        assert_eq!(
            guest_p2p_status_word(GuestP2pStatus::Unavailable),
            guest::direct_p2p_relayed_status(guest::DIRECT_P2P_STATUS_UNAVAILABLE)
        );
    }

    #[test]
    fn statistics_show_what_is_known_and_a_dash_for_what_is_not() {
        let values = |stats| {
            stat_rows(stats)
                .into_iter()
                .map(|row| row.value)
                .collect::<Vec<_>>()
        };
        let mut stats = SessionStats {
            rtt_us: Some(4_260),
            bitrate_received_bps: Some(12_340_000),
            frames_received_per_second: Some(60.0),
            frames_presented_per_second: Some(59.94),
            receive_to_present_us: Some(8_000),
            loss_events: 3,
            encoded_width: Some(1920),
            encoded_height: Some(1080),
            datagram_size: Some(1200),
            selected_path: Some(PathClass::Wired),
            codec: Some(super::super::VideoCodec::Av1),
            ..SessionStats::default()
        };
        let unknown = |values: &[String]| {
            values
                .iter()
                .filter(|value| *value == app::STAT_UNKNOWN)
                .count()
        };
        let known_only = values(stats);
        assert_eq!(
            known_only[..9],
            [
                "1920 × 1080",
                "59.9 fps",
                "12.34 Mbit/s",
                "4.3 ms",
                "8.0 ms",
                "3",
                "1200 bytes",
                "Wired",
                "AV1"
            ]
        );
        // The rows quality controls add all wait for numbers the core does not have yet.
        assert_eq!(unknown(&known_only[9..]), known_only.len() - 9);
        stats.encoded_width = None;
        stats.rtt_us = None;
        stats.selected_path = None;
        stats.codec = None;
        assert_eq!(unknown(&values(stats)[..9]), 4);
    }

    /// The codec the host chose reaches the panel's Codec row and the `--stats` word in every
    /// codec's own name.
    #[test]
    fn statistics_name_every_codec_the_host_can_choose() {
        let row = |codec| {
            let stats = SessionStats {
                codec,
                ..SessionStats::default()
            };
            stat_rows(stats)
                .into_iter()
                .find(|row| row.label == app::CODEC)
                .map(|row| row.value)
        };
        assert_eq!(row(Some(VideoCodec::H264)).as_deref(), Some("H.264"));
        assert_eq!(row(Some(VideoCodec::Hevc)).as_deref(), Some("HEVC"));
        assert_eq!(row(Some(VideoCodec::Av1)).as_deref(), Some("AV1"));
        assert_eq!(row(None).as_deref(), Some(app::STAT_UNKNOWN));
        let words: Vec<_> = [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1]
            .map(codec_stats_word)
            .into();
        assert_eq!(words, ["h264", "hevc", "av1"]);
    }

    #[test]
    fn statistics_say_the_quality_numbers_beside_the_ones_that_were_there() {
        let stats = SessionStats {
            loss_fraction: Some(0.0512),
            frames_decoded_not_presented: Some(40),
            host_target_bitrate_bps: Some(24_000_000),
            host_fps_cap: Some(60),
            host_capture_width: Some(2560),
            host_capture_height: Some(1440),
            host_max_qp: Some(38),
            picture_delay_us: Some(12_340),
            picture_delay_clock_error_us: Some(1_500),
            quality_condition: Some(QualityCondition::Lossy),
            quality_last_change: Some(QualityChange::SizeDown),
            quality_last_reason: Some(QualityReason::Loss),
            quality_last_change_age_ms: Some(12_700),
            ..SessionStats::default()
        };
        let rows = stat_rows(stats);
        let said = |label: &str| {
            let row = rows.iter().find(|row| row.label == label);
            row.unwrap_or_else(|| panic!("no row {label}"))
                .value
                .clone()
        };
        assert_eq!(said(quality::STAT_LOSS), "5.1 %");
        assert_eq!(said(quality::STAT_NOT_PRESENTED), "40");
        assert_eq!(said(quality::STAT_HOST_TARGET), "24.00 Mbit/s");
        assert_eq!(said(quality::STAT_FRAME_RATE_CAP), "60 fps");
        assert_eq!(said(quality::STAT_CAPTURE), "2560 × 1440");
        assert_eq!(said(quality::STAT_MAX_QP), "38");
        assert_eq!(said(quality::STAT_PICTURE_DELAY), "12.3 ms ± 1.5 ms");
        assert_eq!(said(quality::STAT_CONDITION), "lossy");
        assert_eq!(said(quality::STAT_LAST_CHANGE), "size down, loss, 12 s ago");
    }

    /// A session with sound adds its rows after the others, each said in its unit, and a
    /// session without sound has none of them.
    #[test]
    fn statistics_say_the_sounds_numbers_only_in_a_session_with_sound() {
        use rdx_words::audio as words;
        let without = stat_rows(SessionStats::default());
        let sound = SessionStats {
            audio_packets_received: Some(1_234),
            audio_packets_lost: Some(5),
            audio_packets_recovered: Some(3),
            audio_packets_late: Some(1),
            audio_concealed_ms: Some(40),
            audio_underruns: Some(2),
            audio_slips: Some(0),
            audio_target_delay_us: Some(40_000),
            audio_current_delay_us: Some(30_500),
            audio_capture_to_playout_us: Some(52_340),
            audio_capture_to_playout_clock_error_us: Some(1_500),
            audio_video_offset_us: Some(-4_000),
            audio_bitrate_received_bps: Some(294_000),
            audio_point: Some(SoundPoint::Reduced),
            ..SessionStats::default()
        };
        let rows = stat_rows(sound);
        assert_eq!(rows[..without.len()], without[..]);
        let added = rows[without.len()..]
            .iter()
            .map(|row| (row.label.as_str(), row.value.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            added,
            [
                (words::STAT_AUDIO_PACKETS, "1234"),
                (words::STAT_AUDIO_LOST, "5"),
                (words::STAT_AUDIO_RECOVERED, "3"),
                (words::STAT_AUDIO_LATE, "1"),
                (words::STAT_AUDIO_CONCEALED, "40 ms"),
                (words::STAT_AUDIO_UNDERRUNS, "2"),
                (words::STAT_AUDIO_SLIPS, "0"),
                (words::STAT_AUDIO_BUFFER, "30.5 ms (target 40.0 ms)"),
                (words::STAT_AUDIO_CAPTURE_TO_PLAYOUT, "52.3 ms ± 1.5 ms"),
                (words::STAT_AUDIO_VIDEO_OFFSET, "-4.0 ms"),
                (words::STAT_AUDIO_BITRATE, "0.29 Mbit/s"),
                (words::STAT_AUDIO_POINT, "reduced"),
            ]
        );
        // Before the buffer has rendered and without a clock bound, the rows wait.
        let early = SessionStats {
            audio_packets_received: Some(12),
            audio_capture_to_playout_us: Some(52_340),
            ..SessionStats::default()
        };
        let rows = stat_rows(early);
        let said = |label: &str| {
            let row = rows.iter().find(|row| row.label == label);
            row.unwrap_or_else(|| panic!("no row {label}"))
                .value
                .clone()
        };
        assert_eq!(said(words::STAT_AUDIO_PACKETS), "12");
        assert_eq!(said(words::STAT_AUDIO_BUFFER), app::STAT_UNKNOWN);
        assert_eq!(said(words::STAT_AUDIO_CAPTURE_TO_PLAYOUT), "52.3 ms");
        assert_eq!(said(words::STAT_AUDIO_POINT), app::STAT_UNKNOWN);
    }

    /// The host's two states say the spec's sentences (§5.6); a session whose sound cannot
    /// reach a device, or stopped, says so; one that plays, is silent or has no sound says
    /// nothing.
    #[test]
    fn the_sound_note_says_why_nothing_plays_and_nothing_while_it_can() {
        let note = |state| sound_note(state);
        assert_eq!(
            note(AudioState::HostOff).as_deref(),
            Some("The host has turned sound sharing off.")
        );
        assert_eq!(
            note(AudioState::HostPaused).as_deref(),
            Some("Sound is paused for a slow connection.")
        );
        let no_output = Some(audio::NO_SOUND_OUTPUT);
        assert_eq!(note(AudioState::NoOutput).as_deref(), no_output);
        let output = AudioFailure::Output;
        assert_eq!(
            note(AudioState::Failed { reason: output }).as_deref(),
            no_output
        );
        let decoder = AudioFailure::Decoder;
        assert_eq!(
            note(AudioState::Failed { reason: decoder }).as_deref(),
            Some(audio::SOUND_STOPPED)
        );
        for quiet in [
            AudioState::Unavailable,
            AudioState::Idle,
            AudioState::Playing,
        ] {
            assert_eq!(note(quiet), None, "{quiet:?}");
        }
    }

    /// The last change reads without a reason it has none for, and without an age that is
    /// not known or belongs to no change; a number this version does not know says "other".
    #[test]
    fn the_last_change_row_leaves_out_what_is_not_known() {
        let row = |change, reason, age| {
            let stats = SessionStats {
                quality_last_change: change,
                quality_last_reason: reason,
                quality_last_change_age_ms: age,
                ..SessionStats::default()
            };
            let rows = stat_rows(stats);
            let row = rows
                .iter()
                .find(|row| row.label == quality::STAT_LAST_CHANGE);
            row.unwrap().value.clone()
        };
        let none = Some(QualityChange::NoChange);
        assert_eq!(row(None, Some(QualityReason::Loss), Some(5_000)), "–");
        assert_eq!(row(none, Some(QualityReason::NoReason), None), "none");
        // A host that has changed nothing still sends an age (a Linux viewer read "none,
        // 71582 min ago"); it is the age of no change, and is left out.
        assert_eq!(
            row(none, Some(QualityReason::NoReason), Some(4_294_920_000)),
            "none"
        );
        assert_eq!(
            row(
                Some(QualityChange::Other(99)),
                Some(QualityReason::Other(99)),
                Some(90_000)
            ),
            "other, other, 1 min ago"
        );
        assert_eq!(
            row(Some(QualityChange::FpsUp), None, Some(400)),
            "fps up, just now"
        );
    }

    /// Microphone words and notes contract: every exported word and `mic_note` variant comes
    /// from `rdx_words::mic::*`, stays strictly GUI-safe (no CLI flags, commands, or terminal
    /// instructions), quiet states return `None`, and `stat_rows` appends mic rows ONLY when
    /// `mic_packets_sent` is present.
    #[test]
    fn microphone_words_notes_and_stats_are_gui_safe_and_complete() {
        let w = microphone_words();
        let all_words = [
            w.microphone.as_str(),
            w.mic_on.as_str(),
            w.mic_off.as_str(),
            w.mic_muted.as_str(),
            w.mic_live.as_str(),
            w.mic_mode.as_str(),
            w.hold_to_talk.as_str(),
            w.continuous.as_str(),
            w.input_device.as_str(),
            w.default_input.as_str(),
            w.noise_suppression.as_str(),
            w.noise_suppression_note.as_str(),
            w.keep_airpods_stereo.as_str(),
            w.keep_airpods_stereo_note.as_str(),
            w.hands_free.as_str(),
            w.hands_free_note.as_str(),
            w.skydive_talk.as_str(),
            w.skydive_toggle.as_str(),
            w.skydive_stop.as_str(),
            w.permission_denied.as_str(),
            w.no_input_device.as_str(),
            w.host_driver_missing.as_str(),
            w.driver_missing_local.as_str(),
            w.host_unsupported.as_str(),
            w.host_disabled.as_str(),
            w.guest_disallowed.as_str(),
            w.driver_error.as_str(),
            w.paused_for_connection.as_str(),
            w.bluetooth_hfp_note.as_str(),
            w.turned_off_reconnect.as_str(),
            w.turned_off_interrupted.as_str(),
            w.aec_unavailable_note.as_str(),
            w.voice_isolation_note.as_str(),
            w.host_mic_setting.as_str(),
            w.host_mic_setting_note.as_str(),
            w.host_mic_install_button.as_str(),
            w.host_mic_uninstall_button.as_str(),
            w.host_mic_installing.as_str(),
            w.host_mic_uninstalling.as_str(),
            w.host_mic_restart_needed.as_str(),
            w.host_mic_turning_on.as_str(),
            w.host_mic_turning_off.as_str(),
            w.host_mic_turn_on_failed.as_str(),
            w.host_mic_turn_off_failed.as_str(),
            w.host_menu_mic_live.as_str(),
        ];
        for text in all_words {
            assert!(!text.is_empty());
            assert!(
                !text.contains("rdx "),
                "CLI command leaked into GUI word: {text}"
            );
            assert!(
                !text.contains("--"),
                "CLI flag leaked into GUI word: {text}"
            );
            let lower = text.to_ascii_lowercase();
            assert!(
                !lower.contains("terminal"),
                "terminal leaked into GUI word: {text}"
            );
        }
        assert!(mic_host_driver_missing_on("Studio".into()).contains("Studio"));

        for quiet in [
            MicUiState::Unavailable,
            MicUiState::Off,
            MicUiState::Starting,
            MicUiState::Active,
        ] {
            assert_eq!(
                mic_note(quiet),
                None,
                "{quiet:?} should have no warning note"
            );
        }
        assert_eq!(
            mic_note(MicUiState::DriverMissing).as_deref(),
            Some(mic::MIC_HOST_DRIVER_MISSING)
        );
        assert_eq!(
            mic_note(MicUiState::HostOff).as_deref(),
            Some(mic::MIC_HOST_DISABLED)
        );
        assert_eq!(
            mic_note(MicUiState::Disallowed).as_deref(),
            Some(mic::MIC_GUEST_DISALLOWED)
        );
        assert_eq!(
            mic_note(MicUiState::Paused).as_deref(),
            Some(mic::MIC_PAUSED_FOR_CONNECTION)
        );
        assert_eq!(
            mic_note(MicUiState::DriverError).as_deref(),
            Some(mic::MIC_DRIVER_ERROR)
        );
        assert_eq!(
            mic_note(MicUiState::TurnedOffReconnect).as_deref(),
            Some(mic::MIC_TURNED_OFF_RECONNECT)
        );
        assert_eq!(
            mic_note(MicUiState::TurnedOffInterrupted).as_deref(),
            Some(mic::MIC_TURNED_OFF_INTERRUPTED)
        );
        assert_eq!(
            mic_note(MicUiState::PermissionDenied).as_deref(),
            Some(mic::MIC_PERMISSION_DENIED)
        );
        assert_eq!(
            mic_note(MicUiState::NoInputDevice).as_deref(),
            Some(mic::MIC_NO_INPUT_DEVICE)
        );

        let without = stat_rows(SessionStats::default());
        let with_mic = SessionStats {
            mic_packets_sent: Some(150),
            mic_packets_dropped: Some(2),
            mic_bitrate_sent_bps: Some(32_000),
            mic_aec_active: Some(true),
            ..SessionStats::default()
        };
        let rows = stat_rows(with_mic);
        assert_eq!(rows[..without.len()], without[..]);
        let added: Vec<_> = rows[without.len()..]
            .iter()
            .map(|r| (r.label.as_str(), r.value.as_str()))
            .collect();
        assert_eq!(
            added,
            [
                (mic::STAT_MIC_PACKETS, "150"),
                (mic::STAT_MIC_BITRATE, "32.0 kbit/s"),
                (mic::STAT_MIC_AEC, mic::STAT_MIC_AEC_ACTIVE),
            ]
        );
    }
}
