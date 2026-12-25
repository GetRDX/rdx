//! The words of a session's sound (the Direct audio design, §5.6, §6.4 and §7): the pill's
//! Sound control and its popover, the line that says why nothing plays, and the statistics
//! rows. The shells take them from here, the macOS one through the viewer core's words.
//!
//! The two host sentences are the spec's. The spec gives no words for the rest; these are
//! unit a0's, and the unit that first shows one may change it.

/// The pill's control and its popover's title.
pub const SOUND: &str = "Sound";
pub const MUTE: &str = "Mute";
pub const UNMUTE: &str = "Unmute";
pub const VOLUME: &str = "Volume";

/// AUDIO_STATE 1.
pub const HOST_TURNED_SOUND_OFF: &str = "The host has turned sound sharing off.";
/// AUDIO_STATE 2.
pub const SOUND_PAUSED_FOR_CONNECTION: &str = "Sound is paused for a slow connection.";
/// The shell has no output device that plays.
pub const NO_SOUND_OUTPUT: &str = "No sound output is available on this computer.";
/// The lane stopped for the session; video and input go on.
pub const SOUND_STOPPED: &str = "Sound stopped for this session.";

// The statistics rows of sound, beside `app::STAT_*` and `quality::STAT_*`.
pub const STAT_AUDIO_PACKETS: &str = "Sound packets";
pub const STAT_AUDIO_LOST: &str = "Sound lost";
pub const STAT_AUDIO_RECOVERED: &str = "Sound recovered";
pub const STAT_AUDIO_LATE: &str = "Sound late";
pub const STAT_AUDIO_CONCEALED: &str = "Sound concealed";
pub const STAT_AUDIO_UNDERRUNS: &str = "Sound underruns";
pub const STAT_AUDIO_SLIPS: &str = "Sound slips";
pub const STAT_AUDIO_BUFFER: &str = "Sound buffer";
pub const STAT_AUDIO_CAPTURE_TO_PLAYOUT: &str = "Sound capture to playout";
pub const STAT_AUDIO_VIDEO_OFFSET: &str = "Sound behind picture";
pub const STAT_AUDIO_BITRATE: &str = "Sound bitrate";
pub const STAT_AUDIO_POINT: &str = "Sound quality";
/// The sound quality row's values: the host's operating point.
pub const POINT_FULL: &str = "full";
pub const POINT_REDUCED: &str = "reduced";
pub const POINT_PAUSED: &str = "paused";

/// The sound buffer row's value: the delay the buffer holds now and the one it aims at,
/// each already written as a time.
pub fn stat_buffer(current: &str, target: &str) -> String {
    format!("{current} (target {target})")
}
