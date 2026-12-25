//! The Direct media lines of a host's latency line (docs/direct.md §11.4): numbers only, in
//! the line's grammar, never an address or a name. Shared by the macOS host, which writes them
//! to `os_log`, and the Windows host, which writes the same lines to a file of its own (the
//! Windows Direct host design, §4.11).

use crate::direct_media::{had_cavlc, had_companion, had_nv12, DirectReport};
use rdx_host::media_primitives::stage_latency::LatencySummary;
#[cfg(any(windows, test))]
use std::fs::{self, OpenOptions};
#[cfg(any(windows, test))]
use std::io::{self, Write};
#[cfg(any(windows, test))]
use std::path::{Path, PathBuf};

#[cfg(any(windows, test))]
/// The Windows host's latency file, in a `logs` folder of the channel directory (the Windows
/// Direct host design, §4.11).
pub(crate) const LOG_FILE: &str = "host-latency.log";
#[cfg(any(windows, test))]
/// Where the file is moved to once it holds this many bytes; the one older file it replaces
/// is the only rotation there is.
pub(crate) const ROTATE_BYTES: u64 = 4 * 1024 * 1024;
#[cfg(any(windows, test))]
/// A line is under this many bytes, `now_us` prefix included, as the macOS lines are under
/// what `os_log` keeps.
pub(crate) const MAX_LINE_BYTES: usize = 1000;

#[cfg(any(windows, test))]
/// The file the Windows host writes the `dm_` lines to, one line per event, each prefixed
/// with the `now_us` time and holding numbers only (§4.11). The Mac side reads it over SSH
/// (`scripts/latency_windows.py`). Writes append; at [`ROTATE_BYTES`] the file moves to
/// `<name>.1`, replacing an older one. A write that fails is counted and never ends the
/// session. Nothing is held open between writes: a session writes a handful of lines at its
/// end, and the file is then free for the reader to take over SSH.
pub(crate) struct LineFile {
    directory: PathBuf,
    file_name: &'static str,
    failed_writes: u64,
}

#[cfg(any(windows, test))]
impl LineFile {
    /// A sink writing the session's latency lines under `directory`, which it makes (one
    /// level, never its parents) on the first write that finds it missing. The parents carry
    /// the access list the channel directory was given, which the new folder inherits.
    pub(crate) fn new(directory: PathBuf) -> Self {
        Self::named(directory, LOG_FILE)
    }

    /// A sink writing `file_name` under `directory`, with the same append and rotation rules.
    pub(crate) fn named(directory: PathBuf, file_name: &'static str) -> Self {
        Self {
            directory,
            file_name,
            failed_writes: 0,
        }
    }

    /// The sink of the installed channel: `logs` beside the LAN store, in a development
    /// build only. A release build, and a computer whose channel directory cannot be found,
    /// get none. So does a host with administrator rights, or one that cannot tell whether it
    /// has them: the account's own programs can change that folder, and a junction there
    /// would turn the writes below into an administrator's writes wherever it points.
    #[cfg(all(windows, feature = "windows-owned-session"))]
    pub(crate) fn installed() -> Option<Self> {
        if rdx_control::CHANNEL != "development"
            || rdx_control::current_process_elevated().unwrap_or(true)
        {
            return None;
        }
        let store = rdx_control::installed_lan_root().ok()?;
        Some(Self::new(store.parent()?.join("logs")))
    }

    /// The report's Direct media lines (§11.4 of docs/direct.md), each stamped with `now_us`.
    /// A Linux host writes its lines to its output instead (`linux_direct`).
    #[cfg(any(windows, all(test, target_os = "macos")))]
    pub(crate) fn write_report(&mut self, now_us: i64, report: &DirectReport) {
        for line in lines(report) {
            self.write_line(now_us, &line);
        }
    }

    /// One line, stamped with `now_us`. A line of [`MAX_LINE_BYTES`] or more is not written.
    pub(crate) fn write_line(&mut self, now_us: i64, line: &str) {
        let stamped = format!("{now_us} {line}");
        if stamped.len() >= MAX_LINE_BYTES || self.append(&stamped).is_err() {
            self.failed_writes += 1;
        }
    }

    /// How many lines could not be written.
    pub(crate) fn failed_writes(&self) -> u64 {
        self.failed_writes
    }

    fn append(&self, stamped: &str) -> io::Result<()> {
        match fs::create_dir(&self.directory) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        let path = self.directory.join(self.file_name);
        let held = fs::metadata(&path).map_or(0, |metadata| metadata.len());
        if held + stamped.len() as u64 + 1 > ROTATE_BYTES {
            fs::rename(&path, rotated(&path))?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        file.write_all(format!("{stamped}\n").as_bytes())
    }
}

/// The Windows host's latency file: a [`LineFile`] writing [`LOG_FILE`].
#[cfg(any(windows, test))]
pub(crate) type LatencyFile = LineFile;

#[cfg(any(windows, test))]
fn rotated(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// The Direct media lines: the `dm_` stages, then the forced key frames by source
/// (docs/direct.md §11.4), then, in a session that settled `quality`, the quality policy's
/// totals, and in one that ran a sound lane, its totals. A line with nothing to say is left
/// out.
pub(crate) fn lines(direct: &DirectReport) -> Vec<String> {
    let quality = direct_quality_stages(direct);
    let audio = direct_audio_stages(direct);
    let lines = [
        direct_stages(direct),
        direct_key_stages(direct),
        quality,
        audio,
    ];
    let lines = lines.into_iter().filter(|stages| !stages.is_empty());
    lines.map(|stages| stage_line(&stages)).collect()
}

pub(crate) fn direct_summary(summary: rdx_direct_media::host::Summary) -> Stage {
    Stage::Group(LatencySummary {
        count: summary.count,
        p50_us: summary.p50_us.into(),
        p90_us: summary.p90_us.into(),
        max_us: summary.max_us.into(),
    })
}

/// The Direct media stages of the latency line, in the order of docs/direct.md §11.4.
pub(crate) fn direct_stages(report: &DirectReport) -> Vec<(&'static str, Stage)> {
    let host = &report.host;
    let mut stages = vec![
        (
            "dm_capture_to_encoded_us",
            direct_summary(host.capture_to_encoded),
        ),
        ("dm_queue_us", direct_summary(host.queue)),
        ("dm_send_us", direct_summary(host.send)),
        ("dm_rtt_us", direct_summary(host.rtt)),
    ];
    stages.extend(
        [
            ("dm_attempts", host.attempts),
            ("dm_validated", host.validated),
            ("dm_presenting_ms", host.presenting_ms),
            ("dm_frames", host.frames),
            ("dm_reencodes", host.reencodes),
            ("dm_key_frames", host.key_frames),
            ("dm_forced_key_frames", host.forced_key_frames),
            ("dm_recover_requests", host.recover_requests),
            ("dm_host_drops", host.host_drops),
            ("dm_loss_events", host.loss_events),
            ("dm_recovered_frames", host.recovered_frames),
            ("dm_bytes_kb", host.bytes / 1_000),
            ("dm_parity_kb", host.parity_bytes / 1_000),
            ("dm_bitrate_kbps", u64::from(host.bitrate_bps) / 1_000),
            ("dm_pace_mbps", host.pace_bps / 1_000_000),
            ("dm_constrained_ms", host.constrained_ms),
            ("dm_heartbeats", report.heartbeats),
            ("dm_send_errors", host.send_errors),
            ("dm_input_items", host.input_items),
            ("dm_input_backpressure", host.input_backpressure),
            ("dm_input_lane_offs", host.input_lane_offs),
            ("dm_failures", host.failures),
            ("dm_last_reason", u64::from(host.last_reason)),
        ]
        .map(|(name, value)| (name, Stage::Scalar(value))),
    );
    stages
}

/// The second Direct media line: forced key frames by source (RECOVER reasons of
/// docs/direct.md §5.12 first), consent pauses and bottleneck cuts, then the scalars only a
/// session without a WebRTC peer has (the standalone Direct session design, "Observability"):
/// they follow what exists and a session beside a peer writes none of them.
pub(crate) fn direct_key_stages(report: &DirectReport) -> Vec<(&'static str, Stage)> {
    let host = &report.host;
    let [frame_lost, frame_gap, decode_error, decode_backlog, stream_error] = host.recover_keys;
    let mut stages: Vec<_> = [
        ("dm_rk_frame_lost", frame_lost),
        ("dm_rk_frame_gap", frame_gap),
        ("dm_rk_decode_error", decode_error),
        ("dm_rk_decode_backlog", decode_backlog),
        ("dm_rk_stream_error", stream_error),
        ("dm_unpause_keys", host.unpause_keys),
        ("dm_consent_pauses", host.consent_pauses),
        ("dm_drop_keys", host.drop_keys),
        ("dm_bottleneck_cuts", host.bottleneck_cuts),
        ("dm_start_keys", host.start_keys),
        ("dm_oversize_keys", host.oversize_keys),
        // NACKs taken, those for a frame no longer held, and the shards sent again (§7.6).
        ("dm_nacks", host.nacks),
        ("dm_nack_unheld", host.nack_unheld),
        ("dm_retx_shards", host.retx_shards),
    ]
    .map(|(name, value)| (name, Stage::Scalar(value)))
    .to_vec();
    if let Some(peerless) = report.peerless {
        // Whether the session's last encoding session had its idle companion session beside it
        // (docs/direct.md §8.1): only a session without a peer asks for one.
        let had_companion = report.encoder.as_ref().is_some_and(had_companion);
        // Whether it took CAVLC entropy coding, which only a session without a peer asks for.
        let had_cavlc = report.encoder.as_ref().is_some_and(had_cavlc);
        // Whether its newest encode took NV12 from capture (docs/direct.md §8.2), which only a
        // session without a peer captures.
        let had_nv12 = report.encoder.as_ref().is_some_and(had_nv12);
        stages.extend(
            [
                ("dm_peerless", 1),
                ("dm_paths_offered", peerless.paths_offered),
                // The class code of `PathClass`, 0 while no attempt validated.
                ("dm_path_class", u64::from(host.path_class)),
                ("dm_grants_sent", peerless.grants_sent),
                ("dm_upgrades", host.upgrades),
                ("dm_companion", u64::from(had_companion)),
                ("dm_cavlc", u64::from(had_cavlc)),
                ("dm_nv12", u64::from(had_nv12)),
                // The wire id of the codec the host answered with, 0 before an answer (§3.4).
                (
                    "dm_codec",
                    host.codec.map_or(0, |codec| u64::from(codec.id())),
                ),
            ]
            .map(|(name, value)| (name, Stage::Scalar(value))),
        );
    }
    // The display switches of a session that settled `displays` (the display-switch design,
    // section 8).
    if let Some(displays) = report.displays {
        stages.extend(
            [
                ("dm_display_switches", displays.switches),
                ("dm_display_fallbacks", displays.fallbacks),
                ("dm_picture_gen", u64::from(displays.picture_gen)),
            ]
            .map(|(name, value)| (name, Stage::Scalar(value))),
        );
    }
    // Input a Windows host's desktop refused, or kept from an elevated window in front.
    if let Some(refused) = report.input_refused {
        stages.push(("dm_input_refused", Stage::Scalar(refused)));
    }
    stages
}

/// The third Direct media line (quality controls, "Stats and reasons"): the quality policy's
/// totals, in a session that settled `quality`, and nothing in any other. `dm_q_mode` is 1
/// for manual and 0 for auto; `dm_q_last_reason` is the wire number of the last change's
/// reason.
pub(crate) fn direct_quality_stages(report: &DirectReport) -> Vec<(&'static str, Stage)> {
    if !report.quality {
        return Vec::new();
    }
    let quality = &report.host.quality;
    [
        ("dm_q_mode", u64::from(quality.manual)),
        ("dm_q_size_downs", quality.size_downs),
        ("dm_q_size_ups", quality.size_ups),
        ("dm_q_fps_changes", quality.fps_changes),
        ("dm_q_reverts", quality.reverts),
        ("dm_q_limited_ms", quality.limited_ms),
        ("dm_q_last_reason", u64::from(quality.last_reason)),
    ]
    .map(|(name, value)| (name, Stage::Scalar(value)))
    .to_vec()
}

/// The fourth Direct media line (the Direct audio design, §7): the sound lane's totals in a
/// session that ran one, and nothing in any other; `dm_audio_source` only when capture said
/// where it took the sound from (issue 171).
pub(crate) fn direct_audio_stages(report: &DirectReport) -> Vec<(&'static str, Stage)> {
    let Some(audio) = report.audio else {
        return Vec::new();
    };
    vec![
        ("dm_audio_encode_us", Stage::Group(audio.encode)),
        ("dm_audio_capture_age_us", Stage::Group(audio.capture_age)),
        ("dm_audio_callback_age_us", Stage::Group(audio.callback_age)),
        ("dm_audio_mailbox_us", Stage::Group(audio.mailbox)),
        ("dm_audio_sent", Stage::Scalar(audio.sent)),
        ("dm_audio_dropped", Stage::Scalar(audio.dropped)),
        ("dm_audio_pauses", Stage::Scalar(audio.pauses)),
        (
            "dm_audio_encoder_errors",
            Stage::Scalar(audio.encoder_errors),
        ),
        ("dm_audio_would_block", Stage::Scalar(audio.would_block)),
        ("dm_audio_send_failed", Stage::Scalar(audio.send_failed)),
        ("dm_audio_over_budget", Stage::Scalar(audio.over_budget)),
        ("dm_audio_no_attempt", Stage::Scalar(audio.no_attempt)),
    ]
    .into_iter()
    .chain((audio.source != 0).then_some(("dm_audio_source", Stage::Scalar(audio.source))))
    .collect()
}

/// Each bottleneck cut's seven scalars, in the order of its note. The names are a contract:
/// a reader takes a note only when it carries exactly these.
pub(crate) fn bottleneck_cuts(
    report: &DirectReport,
    started_us: i64,
) -> Vec<[(&'static str, i64); 7]> {
    let mbps = |bps: u64| i64::try_from(bps / 1_000_000).unwrap_or(i64::MAX);
    report
        .host
        .bottlenecks
        .iter()
        .map(|cut| {
            [
                ("bottleneck_at_ms", (cut.at_us - started_us) / 1_000),
                ("bottleneck_shards", cut.shards.into()),
                ("bottleneck_recv_spread_us", cut.recv_spread_us.into()),
                ("bottleneck_send_spread_us", cut.send_spread_us.into()),
                ("bottleneck_pace_before_mbps", mbps(cut.pace_before_bps)),
                ("bottleneck_pace_after_mbps", mbps(cut.pace_after_bps)),
                ("bottleneck_target_mbps", mbps(cut.target_bps)),
            ]
        })
        .collect()
}

/// Two `direct_media` notes per bottleneck cut, times in ms after Direct media started: the seven contract scalars,
/// then the send spread the pacer judged the cut's sample by (`bottleneck_judged_at_ms`,
/// `bottleneck_judged_send_spread_us`). A reader that takes only notes of exactly the seven leaves the second out.
pub(crate) fn bottleneck_notes(report: &DirectReport, started_us: i64) -> Vec<String> {
    let contract = bottleneck_cuts(report, started_us)
        .into_iter()
        .map(|cut| cut.map(|(name, value)| format!("{name}={value}")).join(" "));
    contract
        .zip(&report.host.bottlenecks)
        .flat_map(|(note, cut)| {
            let judged = format!(
                "bottleneck_judged_at_ms={} bottleneck_judged_send_spread_us={}",
                (cut.at_us - started_us) / 1_000,
                cut.judged_send_spread_us
            );
            [note, judged]
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Stage {
    Group(LatencySummary),
    Scalar(u64),
}

/// Whether a stage name fits the log grammar `^[a-z][a-z0-9_]{0,47}$`.
pub(crate) fn is_stage_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=48).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
}

/// Formats stages in the latency line's grammar: groups as
/// `<name> count=N p50=N p90=N max=N`, scalars as `<name>=N`, separated by spaces.
pub(crate) fn stage_line(stages: &[(&'static str, Stage)]) -> String {
    let mut line = Vec::new();
    for (name, stage) in stages {
        if !is_stage_name(name) {
            continue;
        }
        line.push(match stage {
            Stage::Group(summary) => format!(
                "{name} count={} p50={} p90={} max={}",
                summary.count,
                summary.p50_us.max(0),
                summary.p90_us.max(0),
                summary.max_us.max(0)
            ),
            Stage::Scalar(value) => format!("{name}={value}"),
        });
    }
    line.join(" ")
}

/// A fresh directory of the test's own, which the test removes.
#[cfg(test)]
fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("rdx-direct-latency-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    directory
}

#[cfg(all(test, windows, feature = "windows-owned-session"))]
mod installed_tests {
    use super::*;

    #[test]
    fn an_elevated_host_writes_no_latency_file_in_the_account_s_folder() {
        let elevated = rdx_control::current_process_elevated().unwrap();
        let expected = !elevated && rdx_control::CHANNEL == "development";
        assert_eq!(LatencyFile::installed().is_some(), expected);
    }
}

#[cfg(test)]
mod sink_tests {
    use super::*;

    #[test]
    fn lines_append_in_order_each_stamped_with_its_time() {
        let directory = scratch("append");
        let mut sink = LatencyFile::new(directory.join("logs"));
        sink.write_line(1_000_000, "dm_attempts=3");
        sink.write_line(1_000_250, "dm_frames=9 dm_failures=0");
        let text = fs::read_to_string(directory.join("logs").join(LOG_FILE)).unwrap();
        assert_eq!(
            text,
            "1000000 dm_attempts=3\n1000250 dm_frames=9 dm_failures=0\n"
        );
        assert_eq!(sink.failed_writes(), 0);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_new_sink_appends_to_the_file_an_earlier_session_left() {
        let directory = scratch("reopen");
        LatencyFile::new(directory.clone()).write_line(1, "dm_attempts=1");
        LatencyFile::new(directory.clone()).write_line(2, "dm_attempts=2");
        let text = fs::read_to_string(directory.join(LOG_FILE)).unwrap();
        assert_eq!(text, "1 dm_attempts=1\n2 dm_attempts=2\n");
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn the_file_rotates_once_at_four_mebibytes_and_keeps_only_one_older_file() {
        let directory = scratch("rotate");
        let mut sink = LatencyFile::new(directory.clone());
        let filler = format!("dm_x={}", "9".repeat(900));
        let older = directory.join("host-latency.log.1");
        let mut index = 0;
        while !older.exists() {
            assert!(index < 10_000, "the file never rotated");
            sink.write_line(index, &filler);
            index += 1;
        }
        let held = fs::metadata(&older).unwrap().len();
        assert!(
            (ROTATE_BYTES - 1_000..=ROTATE_BYTES).contains(&held),
            "{held} bytes: a full file moves, one line short of the limit"
        );
        assert_eq!(
            fs::read_to_string(directory.join(LOG_FILE)).unwrap(),
            format!("{} {filler}\n", index - 1),
            "the line that did not fit starts the new file"
        );

        // A second rotation replaces the older file: there is never a `.2`.
        let first_older = fs::read_to_string(&older).unwrap();
        let mut writes = 0;
        while fs::read_to_string(&older).unwrap() == first_older {
            assert!(writes < 10_000, "the file never rotated again");
            sink.write_line(index + writes, &filler);
            writes += 1;
        }
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
        assert_eq!(sink.failed_writes(), 0);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_failed_write_is_counted_and_the_sink_keeps_going() {
        let directory = scratch("failed");
        // A file where the folder should be: neither the folder nor the file can be made.
        let blocker = directory.join("logs");
        fs::write(&blocker, b"in the way").unwrap();
        let mut sink = LatencyFile::new(blocker.clone());
        sink.write_line(1, "dm_attempts=1");
        sink.write_line(2, "dm_attempts=1");
        assert_eq!(sink.failed_writes(), 2);
        fs::remove_file(&blocker).unwrap();
        sink.write_line(3, "dm_attempts=1");
        assert_eq!(
            sink.failed_writes(),
            2,
            "a later write that works is not counted"
        );
        assert_eq!(
            fs::read_to_string(blocker.join(LOG_FILE)).unwrap(),
            "3 dm_attempts=1\n"
        );
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn the_parents_of_the_folder_are_never_made() {
        let directory = scratch("parents");
        let mut sink = LatencyFile::new(directory.join("missing").join("logs"));
        sink.write_line(1, "dm_attempts=1");
        assert_eq!(sink.failed_writes(), 1);
        assert!(!directory.join("missing").exists());
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_line_of_a_thousand_bytes_is_refused_and_one_just_under_is_written() {
        let directory = scratch("long");
        let mut sink = LatencyFile::new(directory.clone());
        let stamp = "5 ";
        sink.write_line(5, &"a".repeat(MAX_LINE_BYTES - stamp.len()));
        assert_eq!(sink.failed_writes(), 1);
        sink.write_line(5, &"a".repeat(MAX_LINE_BYTES - stamp.len() - 1));
        assert_eq!(sink.failed_writes(), 1);
        let text = fs::read_to_string(directory.join(LOG_FILE)).unwrap();
        assert_eq!(text.len(), MAX_LINE_BYTES);
        fs::remove_dir_all(&directory).unwrap();
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_report_is_written_as_its_dm_lines_in_order_each_stamped() {
        let directory = scratch("report");
        let mut sink = LatencyFile::new(directory.clone());
        let mut report = keyed_report();
        report.quality = true;
        sink.write_report(7_000_000, &report);
        let text = fs::read_to_string(directory.join(LOG_FILE)).unwrap();
        let expected: String = lines(&report)
            .iter()
            .map(|line| format!("7000000 {line}\n"))
            .collect();
        assert_eq!(text, expected);
        assert_eq!(text.lines().count(), 3);
        assert!(text.lines().all(|line| line.len() < MAX_LINE_BYTES));
        assert_eq!(sink.failed_writes(), 0);
        fs::remove_dir_all(&directory).unwrap();
    }

    /// The latency line's names and grammar, as `docs/latency.md` parses them.
    pub(crate) fn assert_line_grammar(line: &str) {
        let mut group = false;
        for token in line.split(' ') {
            match token.split_once('=') {
                None => {
                    assert!(is_stage_name(token), "{token}");
                    group = true;
                }
                Some((key, value)) => {
                    assert!(value.bytes().all(|byte| byte.is_ascii_digit()), "{token}");
                    if group && ["count", "p50", "p90"].contains(&key) {
                        continue;
                    }
                    assert!(key == "max" && group || is_stage_name(key), "{token}");
                    group = false;
                }
            }
        }
    }

    /// Worst-case realistic values: counts up to 10^6; microseconds, milliseconds and
    /// kilobytes up to 10^7.
    pub(crate) fn worst_case(stages: Vec<(&'static str, Stage)>) -> Vec<(&'static str, Stage)> {
        const WORST_GROUP: LatencySummary = LatencySummary {
            count: 1_000_000,
            p50_us: 10_000_000,
            p90_us: 10_000_000,
            max_us: 10_000_000,
        };
        stages
            .into_iter()
            .map(|(name, stage)| match stage {
                Stage::Group(_) => (name, Stage::Group(WORST_GROUP)),
                Stage::Scalar(_)
                    if ["_us", "_ms", "_kb", "_kbps"]
                        .iter()
                        .any(|unit| name.ends_with(unit)) =>
                {
                    (name, Stage::Scalar(10_000_000))
                }
                Stage::Scalar(_) => (name, Stage::Scalar(1_000_000)),
            })
            .collect()
    }

    pub(crate) fn direct_report() -> DirectReport {
        let summary = |p50| rdx_direct_media::host::Summary {
            count: 1_234_567,
            p50_us: p50,
            p90_us: p50 * 2,
            max_us: 9_999_999,
        };
        DirectReport {
            host: rdx_direct_media::host::HostStats {
                attempts: 3,
                validated: 2,
                presenting_ms: 3_600_000,
                frames: 1_234_567,
                key_frames: 123,
                bytes: 98_765_432_100,
                parity_bytes: 9_876_543_210,
                bitrate_bps: 25_000_000,
                pace_bps: 300_000_000,
                failures: 1,
                last_reason: 22,
                reencodes: 1_234_567,
                capture_to_encoded: summary(3_750),
                queue: summary(120),
                send: summary(900),
                rtt: summary(2_500),
                ..Default::default()
            },
            encoder: None,
            heartbeats: 42,
            peerless: None,
            quality: false,
            audio: None,
            displays: None,
            input_refused: None,
        }
    }

    fn cut(at_us: i64) -> rdx_direct_media::host::BottleneckCut {
        rdx_direct_media::host::BottleneckCut {
            at_us,
            shards: 48,
            recv_spread_us: 3_400,
            send_spread_us: 900,
            judged_send_spread_us: 600,
            pace_before_bps: 300_000_000,
            pace_after_bps: 240_999_999,
            target_bps: 150_000_000,
        }
    }

    /// A report whose forced key frames come from every source, with two bottleneck cuts.
    pub(crate) fn keyed_report() -> DirectReport {
        let mut report = direct_report();
        let host = &mut report.host;
        host.recover_keys = [1, 2, 3, 4, 5];
        host.unpause_keys = 6;
        host.consent_pauses = 7;
        host.drop_keys = 8;
        host.bottleneck_cuts = 9;
        host.start_keys = 10;
        host.oversize_keys = 11;
        host.nacks = 12;
        host.nack_unheld = 13;
        host.retx_shards = 14;
        host.bottlenecks = vec![cut(5_000_000 + 1_234_567), cut(5_000_000 + 2_000_000)];
        report
    }

    #[test]
    fn stage_names_follow_the_log_grammar() {
        for name in ["a", "frame_pickup_us", "x9_", &"a".repeat(48)] {
            assert!(is_stage_name(name), "{name}");
        }
        for name in ["", "9a", "_a", "A", "a-b", "a b", &"a".repeat(49)] {
            assert!(!is_stage_name(name), "{name}");
        }
        assert_eq!(
            stage_line(&[("Bad", Stage::Scalar(1)), ("good", Stage::Scalar(2))]),
            "good=2"
        );
    }

    #[test]
    fn each_cut_is_a_note_of_exactly_the_seven_contract_scalars_and_a_note_of_its_judged_spread() {
        let mut report = keyed_report();
        assert_eq!(
            bottleneck_notes(&report, 5_000_000),
            [
                "bottleneck_at_ms=1234 bottleneck_shards=48 bottleneck_recv_spread_us=3400 \
                 bottleneck_send_spread_us=900 bottleneck_pace_before_mbps=300 \
                 bottleneck_pace_after_mbps=240 bottleneck_target_mbps=150",
                "bottleneck_judged_at_ms=1234 bottleneck_judged_send_spread_us=600",
                "bottleneck_at_ms=2000 bottleneck_shards=48 bottleneck_recv_spread_us=3400 \
                 bottleneck_send_spread_us=900 bottleneck_pace_before_mbps=300 \
                 bottleneck_pace_after_mbps=240 bottleneck_target_mbps=150",
                "bottleneck_judged_at_ms=2000 bottleneck_judged_send_spread_us=600",
            ]
        );
        report.host.bottlenecks = (0..16).map(|index| cut(5_000_000 + index)).collect();
        let notes = bottleneck_notes(&report, 5_000_000);
        assert_eq!(notes.len(), 32);
        for (index, note) in notes.iter().enumerate() {
            let names: Vec<&str> = note
                .split(' ')
                .map(|token| token.split_once('=').unwrap().0)
                .collect();
            assert_eq!(names.len(), if index % 2 == 0 { 7 } else { 2 }, "{note}");
            assert!(names.iter().all(|name| is_stage_name(name)), "{note}");
        }
    }

    /// A Windows host's count of input its desktop refused rides on the second line; a host
    /// that does not count it writes no name for it.
    #[test]
    fn refused_input_is_a_scalar_of_the_key_line_only_where_it_is_counted() {
        let mut report = keyed_report();
        let names = |report: &DirectReport| -> Vec<&'static str> {
            direct_key_stages(report)
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        };
        assert!(!names(&report).contains(&"dm_input_refused"));
        report.input_refused = Some(0);
        assert!(stage_line(&direct_key_stages(&report)).ends_with(" dm_input_refused=0"));
        report.input_refused = Some(17);
        assert!(stage_line(&direct_key_stages(&report)).ends_with(" dm_input_refused=17"));
        assert!(!stage_line(&direct_stages(&report)).contains("dm_input_refused"));
    }

    #[test]
    fn each_latency_line_with_worst_case_values_fits_os_log_in_the_grammar() {
        let mut report = keyed_report();
        report.quality = true;
        report.input_refused = Some(1);
        report.audio = Some(crate::direct_media::AudioReport {
            source: 2,
            ..crate::direct_media::AudioReport::default()
        });
        for stages in [
            direct_stages(&report),
            direct_key_stages(&report),
            direct_quality_stages(&report),
            direct_audio_stages(&report),
        ] {
            let line = stage_line(&worst_case(stages));
            assert_line_grammar(&line);
            let names = line
                .split(' ')
                .map(|token| token.split_once('=').map_or(token, |(name, _)| name))
                .filter(|name| !["count", "p50", "p90", "max"].contains(name));
            assert!(
                names.into_iter().all(|name| name.starts_with("dm_")),
                "the bench merges lines of dm_ names only: {line}"
            );
            assert!(line.len() < 1000, "{} bytes: {line}", line.len());
        }
    }
}
