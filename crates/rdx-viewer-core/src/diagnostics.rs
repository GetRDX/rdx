//! What Copy Diagnostics copies (the viewer shell design, "Statistics overlay"): the build,
//! what admission settled, the session's numbers and its state history.
//!
//! Every line is made of numbers, of names this crate words itself (states, reasons, path
//! classes, feature names it asked for) and of nothing else: no device or host name, no
//! address, no node id, no key and nothing of the clipboard but an action's direction, size
//! and result.

use crate::facade::{
    ClipboardEvent, HostPlatform, InputState, PathClass, SessionStats, TailscalePath,
};
use std::collections::VecDeque;
use std::fmt::Write;
use std::time::Duration;

/// How many of the newest states are kept.
const KEPT: usize = 64;

/// The session's states in order, each with when it began, counted from the session's start.
pub(crate) struct History {
    began: Duration,
    states: VecDeque<(Duration, String)>,
    /// How many older states were let go of.
    dropped: u64,
}

impl History {
    pub(crate) fn new(now: Duration) -> Self {
        let mut history = Self {
            began: now,
            states: VecDeque::new(),
            dropped: 0,
        };
        history.note(now, "connecting".to_owned());
        history
    }

    /// The session is in `state` from `now` on. `state` holds reason names and nothing else.
    pub(crate) fn note(&mut self, now: Duration, state: String) {
        if self.states.len() >= KEPT {
            self.states.pop_front();
            self.dropped += 1;
        }
        self.states
            .push_back((now.saturating_sub(self.began), state));
    }
}

/// What a session knows of itself at one moment.
pub(crate) struct Snapshot<'a> {
    pub history: &'a History,
    pub stats: SessionStats,
    /// None until the host answered.
    pub features: Option<&'a [String]>,
    pub host_platform: Option<HostPlatform>,
    pub input: Option<InputState>,
    /// The clipboard event given last.
    pub clipboard: Option<ClipboardEvent>,
}

fn shown<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}

fn class(path: PathClass) -> &'static str {
    path.name()
}

fn tunnel(path: TailscalePath) -> &'static str {
    match path {
        TailscalePath::Direct => "direct",
        TailscalePath::Relayed => "relayed",
        TailscalePath::PeerRelay => "peer_relay",
    }
}

pub(crate) fn render(snapshot: &Snapshot<'_>) -> String {
    let Snapshot {
        history,
        stats,
        features,
        host_platform,
        input,
        clipboard,
    } = snapshot;
    let mut text = String::new();
    // Writing to a string does not fail.
    let _ = writeln!(
        text,
        "RDX {} ({}), session protocol {}, Direct 2",
        env!("CARGO_PKG_VERSION"),
        rdx_protocol::CHANNEL,
        rdx_protocol::SESSION_PROTOCOL
    );
    let features = features.map(|names| names.join(" "));
    let _ = writeln!(text, "features: {}", shown(features));
    let platform = host_platform.map(|platform| format!("{platform:?}").to_lowercase());
    let _ = writeln!(text, "host platform: {}", shown(platform));
    let input = input.map(|state| format!("{state:?}").to_lowercase());
    let _ = writeln!(text, "input: {}", shown(input));
    let size = stats.encoded_width.zip(stats.encoded_height);
    let size = size.map(|(width, height)| format!("{width}x{height}"));
    let _ = writeln!(text, "encoded size: {}", shown(size));
    let rate = stats.frames_presented_per_second;
    let _ = writeln!(text, "frames presented: {}", shown(rate.map(per_second)));
    let megabits = |bits: u64| format!("{:.1} Mbit/s", bits as f64 / 1e6);
    let bitrate = stats.bitrate_received_bps.map(megabits);
    let _ = writeln!(text, "bitrate: {}", shown(bitrate));
    let _ = writeln!(text, "round trip: {}", shown(stats.rtt_us.map(millis)));
    let present = stats.receive_to_present_us.map(millis);
    let _ = writeln!(text, "receive to present: {}", shown(present));
    let _ = writeln!(text, "loss events: {}", stats.loss_events);
    let _ = writeln!(text, "datagram size: {}", shown(stats.datagram_size));
    let _ = writeln!(
        text,
        "path class: {}",
        shown(stats.selected_path.map(class))
    );
    let _ = writeln!(
        text,
        "tailscale: {}",
        shown(stats.tailscale_path.map(tunnel))
    );
    let clipboard = clipboard.map(|event| match event {
        ClipboardEvent::Started { direction, .. } => {
            format!("{direction:?} started").to_lowercase()
        }
        ClipboardEvent::Ended {
            direction,
            status,
            bytes,
            ..
        } => format!("{direction:?} {status:?}, {bytes} bytes").to_lowercase(),
        ClipboardEvent::Access { status } => format!("access {status:?}").to_lowercase(),
        ClipboardEvent::KeysNotice { notice } => format!("notice {notice:?}").to_lowercase(),
    });
    let _ = writeln!(text, "clipboard: {}", shown(clipboard));
    let _ = writeln!(text, "states:");
    if history.dropped > 0 {
        let _ = writeln!(text, "  ({} earlier)", history.dropped);
    }
    for (at, state) in &history.states {
        let _ = writeln!(text, "  +{:.3} s {state}", at.as_secs_f64());
    }
    text
}

fn per_second(rate: f64) -> String {
    format!("{rate:.1}/s")
}

fn millis(micros: u32) -> String {
    format!("{:.1} ms", f64::from(micros) / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is copied names the build, what was settled, the numbers of the statistics
    /// overlay and every state with its time, oldest first, and keeps to the newest states
    /// of a session that went through many. A shell copies the text as it is, so a line
    /// that lost its number or a history out of order is what the person would paste.
    #[test]
    fn the_copy_holds_the_overlays_numbers_and_the_states_in_order_with_their_times() {
        let second = Duration::from_secs(1);
        let mut history = History::new(second * 100);
        history.note(second * 101, "presenting".to_owned());
        history.note(second * 103 + second / 2, "ended HostStopped".to_owned());
        let features = ["input".to_owned(), "cursor".to_owned()];
        let stats = SessionStats {
            rtt_us: Some(1500),
            bitrate_received_bps: Some(12_340_000),
            frames_presented_per_second: Some(59.94),
            receive_to_present_us: Some(4200),
            loss_events: 3,
            encoded_width: Some(1280),
            encoded_height: Some(800),
            datagram_size: Some(1200),
            selected_path: Some(PathClass::Wired),
            ..SessionStats::default()
        };
        let text = render(&Snapshot {
            history: &history,
            stats,
            features: Some(&features),
            host_platform: Some(HostPlatform::Macos),
            input: Some(InputState::Controlling),
            clipboard: None,
        });
        let expected = [
            "features: input cursor",
            "host platform: macos",
            "input: controlling",
            "encoded size: 1280x800",
            "frames presented: 59.9/s",
            "bitrate: 12.3 Mbit/s",
            "round trip: 1.5 ms",
            "receive to present: 4.2 ms",
            "loss events: 3",
            "datagram size: 1200",
            "path class: wired",
            "tailscale: -",
            "clipboard: -",
            "states:",
            "  +0.000 s connecting",
            "  +1.000 s presenting",
            "  +3.500 s ended HostStopped",
        ];
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("RDX "), "{}", lines[0]);
        assert_eq!(lines[1..], expected);

        for state in 0..100 {
            history.note(second * 200, format!("state {state}"));
        }
        let text = render(&Snapshot {
            history: &history,
            stats: SessionStats::default(),
            features: None,
            host_platform: None,
            input: None,
            clipboard: None,
        });
        let states: Vec<&str> = text.lines().skip_while(|line| *line != "states:").collect();
        assert_eq!(states.len(), 2 + KEPT);
        assert_eq!(states[1], "  (39 earlier)");
        assert_eq!(states[2], "  +100.000 s state 36");
        assert!(text.contains("features: -\n") && text.contains("round trip: -\n"));
    }
}
