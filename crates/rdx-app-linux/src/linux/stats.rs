//! The hand forms' `--stats` line (`docs/native-viewer.md`, "Statistics and diagnostics"):
//! once a second on standard error, one line written whole, in the macOS app's order and
//! format, since `scripts/latency_bench.py` reads its fields by name.

use rdx_viewer_core::facade::{codec_stats_word, PathClass, SessionStats, TailscalePath};

/// The line for `stats`; `display` is the core's `display_stat` of the session's list.
pub fn line(stats: &SessionStats, display: &str) -> String {
    let milliseconds =
        |value: Option<u32>| value.map(|us| format!("{:.2}", f64::from(us) / 1000.0));
    let rate = |value: Option<f64>| value.map(|rate| format!("{rate:.1}"));
    let size = stats
        .encoded_width
        .zip(stats.encoded_height)
        .map(|(width, height)| format!("{width}x{height}"));
    let fields: [(&str, Option<String>); 16] = [
        ("rtt_ms", milliseconds(stats.rtt_us)),
        ("rtt_min_ms", milliseconds(stats.rtt_min_us)),
        (
            "mbps",
            stats
                .bitrate_received_bps
                .map(|bps| format!("{:.2}", bps as f64 / 1_000_000.0)),
        ),
        ("fps_received", rate(stats.frames_received_per_second)),
        ("fps_presented", rate(stats.frames_presented_per_second)),
        ("decode_ms", milliseconds(stats.receive_to_decode_us)),
        ("present_ms", milliseconds(stats.receive_to_present_us)),
        ("loss_events", Some(stats.loss_events.to_string())),
        ("recovered", Some(stats.frames_recovered.to_string())),
        ("dropped", Some(stats.frames_dropped.to_string())),
        ("size", size),
        ("datagram", stats.datagram_size.map(|size| size.to_string())),
        (
            "path",
            stats.selected_path.map(|path| path_word(path).to_owned()),
        ),
        (
            "tailscale",
            stats
                .tailscale_path
                .map(|path| tailscale_word(path).to_owned()),
        ),
        // The bench reads `path` and `codec` by name, so a field appended is safe.
        ("display", Some(display.to_owned())),
        ("codec", stats.codec.map(codec_stats_word)),
    ];
    let mut line = String::from("rdx-viewer: stats");
    for (name, value) in fields {
        line.push_str(&format!(" {name}={}", value.as_deref().unwrap_or("-")));
    }
    line
}

fn path_word(path: PathClass) -> &'static str {
    match path {
        PathClass::Wired => "wired",
        PathClass::Wifi => "wifi",
        PathClass::Tailscale => "tailscale",
        PathClass::Other => "other",
    }
}

fn tailscale_word(path: TailscalePath) -> &'static str {
    match path {
        TailscalePath::Direct => "direct",
        TailscalePath::Relayed => "relayed",
        TailscalePath::PeerRelay => "peer_relay",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_viewer_core::facade::VideoCodec;

    /// The documented example line, field for field, and a session that knows nothing yet.
    #[test]
    fn the_line_is_the_documented_one() {
        let stats = SessionStats {
            rtt_us: Some(1_500),
            rtt_min_us: Some(900),
            bitrate_received_bps: Some(12_340_000),
            frames_received_per_second: Some(60.0),
            frames_presented_per_second: Some(60.0),
            receive_to_decode_us: Some(2_100),
            receive_to_present_us: Some(6_250),
            loss_events: 3,
            frames_recovered: 2,
            frames_dropped: 1,
            encoded_width: Some(2560),
            encoded_height: Some(1440),
            datagram_size: Some(1200),
            selected_path: Some(PathClass::Wired),
            tailscale_path: Some(TailscalePath::Direct),
            codec: Some(VideoCodec::Av1),
            ..SessionStats::default()
        };
        assert_eq!(
            line(&stats, "1/2"),
            "rdx-viewer: stats rtt_ms=1.50 rtt_min_ms=0.90 mbps=12.34 fps_received=60.0 \
             fps_presented=60.0 decode_ms=2.10 present_ms=6.25 loss_events=3 recovered=2 \
             dropped=1 size=2560x1440 datagram=1200 path=wired tailscale=direct display=1/2 \
             codec=av1"
        );
        assert_eq!(
            line(&SessionStats::default(), "-"),
            "rdx-viewer: stats rtt_ms=- rtt_min_ms=- mbps=- fps_received=- fps_presented=- \
             decode_ms=- present_ms=- loss_events=0 recovered=0 dropped=0 size=- datagram=- \
             path=- tailscale=- display=- codec=-"
        );
    }
}
