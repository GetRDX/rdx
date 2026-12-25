//! The words of quality controls (`docs/superpowers/specs/2026-10-07-quality-controls-design.md`):
//! the poor-connection notice and its actions, the labels of the controls, the statistics
//! rows that step 3 adds and the one-line summary of saved settings that `rdx quality`, the
//! interface and the app's shells say. The Windows shell reads them from here; the generated
//! Swift through the viewer core's facade (`facade::words`).
//!
//! A sentence names no device, no address and no key.

// The notice ("Poor-connection notice", "Words and action"), one sentence a condition. The
// relayed one begins as [`crate::path_relayed`] says a relayed route without its region, and
// goes on to say what helps.
pub const NOTICE_BANDWIDTH_LIMITED: &str =
    "The connection is too slow for this picture. A lower resolution would keep it smooth.";
pub const NOTICE_LOSSY: &str = "The network is losing data, which causes stutter. A wired or \
    closer Wi-Fi connection would help.";
pub const NOTICE_HIGH_JITTER: &str =
    "The network's timing is uneven, which adds delay. A wired connection would help.";
pub const NOTICE_RELAYED: &str =
    "Relayed through Tailscale: expect higher latency. A direct connection would be faster.";
pub const NOTICE_HOST_BUSY: &str =
    "The host computer is too busy to send this picture. A lower resolution would help.";
pub const NOTICE_VIEWER_BUSY: &str =
    "This device cannot keep up with this picture. A lower resolution would help.";

// The notice's actions, and dismissing it for a host.
pub const SWITCH_TO_AUTO: &str = "Switch to Auto";
pub const OPEN_QUALITY_SETTINGS: &str = "Open quality settings";
pub const DONT_SHOW_AGAIN_FOR_THIS_HOST: &str = "Don't show again for this host";

// The controls ("Controls"). The priority's five stops are named at the two ends and the
// middle, as the spec names them.
pub const MODE_AUTO: &str = "Auto";
pub const MODE_MANUAL: &str = "Manual";
pub const QUALITY: &str = "Quality";
pub const APPLYING: &str = "Applying…";
pub const MODE: &str = "Mode";
pub const PRESETS: &str = "Presets";
pub const CURRENT_OUTPUT: &str = "Current output";
pub const NATIVE: &str = "Native";
pub const ENFORCED_FRAME_LIMIT: &str = "Frame limit";
pub const TARGET_BITRATE: &str = "Target bitrate";
pub const UNAVAILABLE: &str = "unavailable";
pub const PRIORITY_PERFORMANCE: &str = "Performance";
pub const PRIORITY_BALANCED: &str = "Balanced";
pub const PRIORITY_QUALITY: &str = "Quality";
/// The stops between the named ones: 1 leans to performance, 3 to quality.
pub const PRIORITY_LEANING_PERFORMANCE: &str = "Leaning performance";
pub const PRIORITY_LEANING_QUALITY: &str = "Leaning quality";
pub const PRESET_NATIVE: &str = NATIVE;
pub const PRESET_SHARP_TEXT: &str = "Sharp text";
pub const PRESET_SMOOTH_MOTION: &str = "Smooth motion";
pub const PRESET_LOW_BANDWIDTH: &str = "Low bandwidth";
pub const FILTER_AUTO: &str = "Auto";
pub const FILTER_BILINEAR: &str = "Bilinear";
pub const FILTER_SHARP: &str = "Sharp";
pub const REDUCE_SOUND: &str = "Reduce sound quality on a poor connection";
/// Beside the sound control while the host's policy has reduced sound.
pub const SOUND_REDUCED: &str = "Sound reduced";
pub const SOUND_UNAVAILABLE: &str = "Sound unavailable";
pub const SOUND_FULL: &str = "Full sound";
pub const SOUND_PAUSED: &str = "Sound paused";
/// Toward a host that did not answer `quality`: the controls are shown disabled with this.
pub const HOST_UNSUPPORTED: &str = "This host's version does not support quality controls";

// The names of the quality popover's rows, and its words for a state ("Controls").
pub const QUALITY_PRIORITY: &str = "Priority";
pub const QUALITY_RESOLUTION: &str = "Resolution";
pub const QUALITY_FRAME_RATE: &str = "Frame rate";
pub const QUALITY_BITRATE: &str = "Bitrate";
pub const QUALITY_FILTER: &str = "Filter";
/// A frame-rate or bitrate limit that is not set.
pub const QUALITY_NO_LIMIT: &str = "No limit";
/// A control's state, said beside its name to a screen reader.
pub const QUALITY_ON: &str = "on";
pub const QUALITY_OFF: &str = "off";
/// The paging buttons of a popover that does not fit a small window.
pub const QUALITY_MORE_OPTIONS: &str = "More options";
pub const QUALITY_PREVIOUS_OPTIONS: &str = "Previous options";

/// The scale slider's value: a whole percent of the host's native long edge.
pub fn quality_percent(percent: u32) -> String {
    format!("{percent} %")
}

/// A frame-rate limit.
pub fn quality_fps(fps: u32) -> String {
    format!("{fps} fps")
}

/// A bitrate limit given in kilobits a second, said in megabits with only the decimals it has
/// (the unit of [`quality_summary`]), and from a thousand megabits up in gigabits, to the
/// megabit.
pub fn quality_mbps(kbps: u32) -> String {
    const KBPS_PER_GBPS: u32 = 1_000_000;
    if kbps >= KBPS_PER_GBPS {
        format!("{} Gbps", trimmed_decimal(kbps / 1000))
    } else {
        format!("{} Mbps", trimmed_decimal(kbps))
    }
}

/// Thousandths as a number without trailing zeros: 4000 is "4", 2500 "2.5", 2345 "2.345".
fn trimmed_decimal(thousandths: u32) -> String {
    let whole = thousandths / 1000;
    let fraction = thousandths % 1000;
    if fraction == 0 {
        return whole.to_string();
    }
    let digits = format!("{fraction:03}");
    format!("{whole}.{}", digits.trim_end_matches('0'))
}

// What `rdx quality` and `/quality` say beside a host's summary ("TUI and CLI").
pub const NOTICES_OFF: &str = "notices off";
/// A saved entry whose key matches no device this computer lists.
pub const DEVICE_NO_LONGER_LISTED: &str = "a device no longer listed";

/// A condition, change or reason by a number this version does not know ("Stats and
/// reasons": it displays as "other" and is never an error).
pub const OTHER: &str = "other";

// What the host's policy found, what it last changed and why ("Stats and reasons"), each
// table in wire order: the word of wire number n is at index n. The words are the spec's
// names, said with spaces.
pub const CONDITION_WORDS: [&str; 8] = [
    "good",
    "bandwidth limited",
    "lossy",
    "high jitter",
    "relayed",
    "host busy",
    "viewer busy",
    "metered",
];
pub const CHANGE_WORDS: [&str; 9] = [
    "none",
    "size down",
    "size up",
    "fps down",
    "fps up",
    "sharper",
    "softer",
    "ceiling down",
    "ceiling up",
];
pub const REASON_WORDS: [&str; 13] = [
    "none",
    "requested",
    "window",
    "bandwidth",
    "loss",
    "relay",
    "encoder slow",
    "decoder slow",
    "display rate",
    "metered",
    "recovered",
    "probe failed",
    "host limit",
];

fn word_of(table: &[&'static str], number: u8) -> &'static str {
    table.get(usize::from(number)).copied().unwrap_or(OTHER)
}

/// The word of a condition by its wire number; [`OTHER`] for a number this version does not
/// know.
pub fn condition_word(number: u8) -> &'static str {
    word_of(&CONDITION_WORDS, number)
}

/// The word of a last change by its wire number; [`OTHER`] for one this version does not
/// know.
pub fn change_word(number: u8) -> &'static str {
    word_of(&CHANGE_WORDS, number)
}

/// The word of a last reason by its wire number; [`OTHER`] for one this version does not
/// know.
pub fn reason_word(number: u8) -> &'static str {
    word_of(&REASON_WORDS, number)
}

// The statistics rows step 3 adds ("Stats and reasons"), beside `app::STAT_*`.
pub const STAT_LOSS: &str = "Loss";
pub const STAT_NOT_PRESENTED: &str = "Not presented";
pub const STAT_HOST_TARGET: &str = "Host target";
pub const STAT_FRAME_RATE_CAP: &str = "Frame-rate cap";
pub const STAT_CAPTURE: &str = "Capture";
pub const STAT_MAX_QP: &str = "Max QP";
pub const STAT_PICTURE_DELAY: &str = "Picture delay";
pub const STAT_CONDITION: &str = "Condition";
pub const STAT_LAST_CHANGE: &str = "Last change";

/// The loss row's value, from a percentage already written with its decimals.
pub fn stat_percent(value: &str) -> String {
    format!("{value} %")
}

/// The picture delay row's value: the delay and the bound on the clock error it was
/// measured with, each already written as a time.
pub fn stat_delay_with_error(delay: &str, error: &str) -> String {
    format!("{delay} ± {error}")
}

/// How long ago the last change was, in the unit that fits.
pub fn stat_age(seconds: u32) -> String {
    match seconds {
        0 => "just now".to_owned(),
        1..=59 => format!("{seconds} s ago"),
        _ => format!("{} min ago", seconds / 60),
    }
}

/// One line for a host's saved settings, or for the default: "Automatic, favouring
/// quality", "Manual, 70 %, up to 60 fps". In auto the priority is said, from "favouring
/// performance" (0) through "balanced" (2) to "favouring quality" (4); in manual the scale
/// and the limits that are set. `scale_permille` is of the host's native long edge;
/// `max_fps` and `max_bitrate_kbps` are 0 for none.
pub fn quality_summary(
    is_manual: bool,
    priority: u8,
    scale_permille: u16,
    max_fps: u8,
    max_bitrate_kbps: u32,
) -> String {
    if !is_manual {
        let leaning = match priority {
            0 => "favouring performance",
            1 => "slightly favouring performance",
            2 => "balanced",
            3 => "slightly favouring quality",
            _ => "favouring quality",
        };
        return format!("Automatic, {leaning}");
    }
    let mut line = format!("Manual, {} %", tenths(u32::from(scale_permille)));
    if max_fps > 0 {
        line.push_str(&format!(", up to {max_fps} fps"));
    }
    if max_bitrate_kbps > 0 {
        line.push_str(&format!(", up to {} Mbps", tenths(max_bitrate_kbps / 100)));
    }
    line
}

/// A count of tenths as a number with one decimal where it has one: 700 is "70", 655 "65.5".
fn tenths(value: u32) -> String {
    match value % 10 {
        0 => format!("{}", value / 10),
        tenth => format!("{}.{tenth}", value / 10),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tables' ends, and the first number past each: a number this version does not
    /// know says "other", never a neighbour's word and never nothing.
    #[test]
    fn each_number_says_its_word_and_an_unknown_one_says_other() {
        assert_eq!(condition_word(0), "good");
        assert_eq!(condition_word(7), "metered");
        assert_eq!(change_word(0), "none");
        assert_eq!(change_word(8), "ceiling up");
        assert_eq!(reason_word(0), "none");
        assert_eq!(reason_word(12), "host limit");
        for unknown in [8, 255] {
            assert_eq!(condition_word(unknown), "other");
        }
        for unknown in [9, 255] {
            assert_eq!(change_word(unknown), "other");
        }
        for unknown in [13, 255] {
            assert_eq!(reason_word(unknown), "other");
        }
    }

    /// The popover's unit labels: a limit that is not a whole megabit keeps its decimals, and
    /// the least bitrate the wire takes (0.5) is not rounded away.
    #[test]
    fn a_limit_is_said_in_its_unit_with_only_the_decimals_it_has() {
        assert_eq!(quality_percent(70), "70 %");
        assert_eq!(quality_fps(60), "60 fps");
        assert_eq!(quality_mbps(4000), "4 Mbps");
        assert_eq!(quality_mbps(2500), "2.5 Mbps");
        assert_eq!(quality_mbps(500), "0.5 Mbps");
        assert_eq!(quality_mbps(2345), "2.345 Mbps");
        // From a thousand megabits up, the unit is gigabits, with only the decimals it has.
        assert_eq!(quality_mbps(999_000), "999 Mbps");
        assert_eq!(quality_mbps(1_000_000), "1 Gbps");
        assert_eq!(quality_mbps(1_500_000), "1.5 Gbps");
        assert_eq!(quality_mbps(2_345_000), "2.345 Gbps");
    }

    /// The spec's two forms ("TUI and CLI") and what lies between them: every priority in
    /// auto, and in manual only the limits that are set, a scale that is not a whole percent
    /// and a bitrate that is not a whole megabit.
    #[test]
    fn a_summary_says_the_mode_and_only_what_is_set() {
        let auto = |priority| quality_summary(false, priority, 1000, 0, 0);
        assert_eq!(auto(0), "Automatic, favouring performance");
        assert_eq!(auto(1), "Automatic, slightly favouring performance");
        assert_eq!(auto(2), "Automatic, balanced");
        assert_eq!(auto(3), "Automatic, slightly favouring quality");
        assert_eq!(auto(4), "Automatic, favouring quality");
        assert_eq!(
            quality_summary(false, 4, 500, 30, 4000),
            "Automatic, favouring quality",
            "auto says the priority alone"
        );
        assert_eq!(
            quality_summary(true, 2, 700, 60, 0),
            "Manual, 70 %, up to 60 fps"
        );
        assert_eq!(quality_summary(true, 0, 1000, 0, 0), "Manual, 100 %");
        assert_eq!(
            quality_summary(true, 1, 655, 0, 2500),
            "Manual, 65.5 %, up to 2.5 Mbps"
        );
        assert_eq!(
            quality_summary(true, 1, 500, 30, 4000),
            "Manual, 50 %, up to 30 fps, up to 4 Mbps"
        );
    }
}
