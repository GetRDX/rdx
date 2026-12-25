//! What a session of a `development` build observes about itself: the session journal, the
//! frame ledger, the input stage stamp, the armed latency probe and the faults.
//!
//! It is made once, as the session starts, from what the shell supplies: the viewer's
//! private runtime directory (`PlatformServices::observation_directory`) holds the requests
//! that arm the journal and the probe, and the journals they write. Without a directory, or
//! without a valid request, nothing is armed and a session only keeps its ledger in memory.

use crate::facade::{PlatformServices, SessionStats, StartOptions};
use crate::fault::Faults;
use crate::journal::{self, locked, Journal};
use crate::ledger::Ledger;
use crate::probe::audio::{self, ArmedAudioProbe};
use crate::request::{
    parse_audio_probe_request, parse_journal_request, parse_probe_request, wall_ms, Directory,
    ProbeRequest, AUDIO_PROBE_REQUEST, JOURNAL_REQUEST, PROBE_REQUEST,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// The session journal's name before its run id.
const JOURNAL_PREFIX: &str = "session-journal-";
/// The probe journal's name before its run id, as `scripts/latency_bench.py` finds it.
const PROBE_PREFIX: &str = "latency-probe-";
/// The audio probe's journal, found the same way.
const AUDIO_PROBE_PREFIX: &str = "audio-probe-";

/// An armed probe: its request, and the journal it writes.
pub(crate) struct ArmedProbe {
    pub request: ProbeRequest,
    pub journal: Journal,
}

pub(crate) struct Dev {
    pub(crate) journal: Option<Arc<Journal>>,
    pub(crate) ledger: Arc<Ledger>,
    pub(crate) faults: Faults,
    probe: Mutex<Option<ArmedProbe>>,
    audio_probe: Mutex<Option<ArmedAudioProbe>>,
    window: Option<(u32, u32)>,
    /// When the first input packet since [`Self::reset_input_stamp`] was handed to the
    /// endpoint, on the core's clock; 0 for none.
    first_input_us: AtomicI64,
}

impl Dev {
    pub(crate) fn arm(services: &dyn PlatformServices, options: &StartOptions) -> Self {
        let directory = services
            .observation_directory()
            .and_then(|path| Directory::open(&path));
        let journal = directory
            .as_ref()
            .and_then(|directory| session_journal(directory, options));
        let probe = directory.as_ref().and_then(probe);
        let audio_probe = directory.as_ref().and_then(audio_probe);
        Self {
            ledger: Arc::new(Ledger::new(journal.clone())),
            journal,
            faults: Faults::default(),
            window: probe.as_ref().and_then(|probe| probe.request.window),
            probe: Mutex::new(probe),
            audio_probe: Mutex::new(audio_probe),
            first_input_us: AtomicI64::new(0),
        }
    }

    /// Writes a session journal record, when one is open.
    pub(crate) fn record(&self, kind: &'static str, fields: Value) {
        if let Some(journal) = &self.journal {
            journal.record(kind, fields);
        }
    }

    /// The session is over: the journal says so and closes.
    pub(crate) fn close_journal(&self) {
        if let Some(journal) = &self.journal {
            journal.close("session_over");
        }
    }

    /// The journal is closed and its writer done, no later than `until`.
    pub(crate) fn finish_journal(&self, until: Instant) {
        if let Some(journal) = &self.journal {
            journal.finish_until("session_over", until);
        }
    }

    pub(crate) fn take_probe(&self) -> Option<ArmedProbe> {
        locked(&self.probe).take()
    }

    pub(crate) fn take_audio_probe(&self) -> Option<ArmedAudioProbe> {
        locked(&self.audio_probe).take()
    }

    /// The window content size the probe request asks for.
    pub(crate) fn probe_window(&self) -> Option<(u32, u32)> {
        self.window
    }

    /// An input packet was handed to the endpoint at `at_us` (t0 of the input stage).
    pub(crate) fn input_sent(&self, at_us: i64) {
        let _ = self
            .first_input_us
            .compare_exchange(0, at_us, Ordering::AcqRel, Ordering::Acquire);
    }

    pub(crate) fn reset_input_stamp(&self) {
        self.first_input_us.store(0, Ordering::Release);
    }

    /// When the first packet since the reset was handed to the endpoint.
    pub(crate) fn input_stamp(&self) -> Option<i64> {
        Some(self.first_input_us.load(Ordering::Acquire)).filter(|at| *at != 0)
    }
}

fn session_journal(directory: &Directory, options: &StartOptions) -> Option<Arc<Journal>> {
    let request = parse_journal_request(&directory.read(JOURNAL_REQUEST)?, wall_ms())?;
    let started = json!({
        "build": {
            "version": env!("CARGO_PKG_VERSION"),
            "channel": rdx_protocol::CHANNEL,
            "protocol": rdx_protocol::SESSION_PROTOCOL,
        },
        "options": {"media_inside_tailscale": options.media_inside_tailscale},
    });
    let journal = Journal::create(
        directory,
        JOURNAL_PREFIX,
        &request.run_id,
        request.duration,
        journal::SESSION,
        started,
    )?;
    Some(Arc::new(journal))
}

fn probe(directory: &Directory) -> Option<ArmedProbe> {
    let request = parse_probe_request(&directory.read(PROBE_REQUEST)?, wall_ms())?;
    let config = &request.config;
    let started = json!({
        "config": {
            "trials": config.trials,
            "input": config.input.name(),
            "gap_min_ms": config.gap_min_ms,
            "gap_max_ms": config.gap_max_ms,
            "timeout_ms": config.timeout_ms,
            "settle_ms": config.settle_ms,
        },
        "window": request.window.map(|(width, height)| json!({"width": width, "height": height})),
    });
    let journal = Journal::create(
        directory,
        PROBE_PREFIX,
        &config.run_id,
        request.duration,
        journal::PROBE,
        started,
    )?;
    Some(ArmedProbe { request, journal })
}

fn audio_probe(directory: &Directory) -> Option<ArmedAudioProbe> {
    let request = parse_audio_probe_request(&directory.read(AUDIO_PROBE_REQUEST)?, wall_ms())?;
    let journal = Journal::create(
        directory,
        AUDIO_PROBE_PREFIX,
        &request.run_id,
        request.duration,
        journal::PROBE,
        audio::started_fields(),
    )?;
    Some(ArmedAudioProbe { request, journal })
}

/// The session journal's `stats` record: `SessionStats` as numbers and class names, null where
/// a value is unknown. The names are `SessionStats`' shortened to keep a record within 512
/// bytes: `bitrate_bps` is `bitrate_received_bps`, `fps_received` and `fps_presented` are
/// `frames_received_per_second` and `frames_presented_per_second`, `to_decode_us` and
/// `to_present_us` are `receive_to_decode_us` and `receive_to_present_us`, `recovered` is
/// `frames_recovered`, `width` and `height` are the
/// encoded size, `datagram` is `datagram_size`, `path` is `selected_path` and `tailscale` is
/// `tailscale_path`.
pub(crate) fn stats_record(stats: &SessionStats) -> Value {
    json!({
        "rtt_us": stats.rtt_us,
        "rtt_min_us": stats.rtt_min_us,
        "bitrate_bps": stats.bitrate_received_bps,
        "fps_received": stats.frames_received_per_second.map(milli),
        "fps_presented": stats.frames_presented_per_second.map(milli),
        "to_decode_us": stats.receive_to_decode_us,
        "to_present_us": stats.receive_to_present_us,
        "loss_events": stats.loss_events,
        "recovered": stats.frames_recovered,
        "frames_dropped": stats.frames_dropped,
        "width": stats.encoded_width,
        "height": stats.encoded_height,
        "datagram": stats.datagram_size,
        "path": stats.selected_path.map(|path| path.name()),
        "tailscale": stats.tailscale_path.map(|path| format!("{path:?}")),
    })
}

/// A rate to three decimals: a sampled float has seventeen digits, and a record is held to
/// 512 bytes.
fn milli(rate: f64) -> f64 {
    (rate * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests;
