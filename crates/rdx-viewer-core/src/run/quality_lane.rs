//! The session thread's part of the quality controls
//! (`docs/superpowers/specs/2026-10-07-quality-controls-design.md`): what is read and saved
//! for the host, when a QUALITY_REQUEST goes out and with what receive report, what a
//! QUALITY_STATE does, and the notice's ticks.
//!
//! A request goes out only on a session whose settled list holds `quality`, asked at each
//! write: a host that did not answer with it takes a request for malformed input and ends
//! the session. A request the control lane refuses as one it does not carry is the host not
//! taking them after all: the session goes on, says so in its log and in the status, and
//! sends none again. A QUALITY_STATE this viewer cannot read breaks the protocol.
//!
//! The host's settings are read once the host let the session in and saved when they
//! change, each on a blocking task: the file is a file, and the folder is the shell's
//! answer (`PlatformServices::settings_root`), whose code may block or panic. A reading
//! that takes too long leaves the session with its own settings. The host is found by the
//! key of the identity it proved (`Session::peer_identity`), never by a name or address.

use super::{Running, BROKEN, RECEIPT_POLL};
use crate::clock;
use crate::facade::{
    InterfaceClass, LogCategory, LogLevel, NetworkPath, QualityMode, QualitySettings, SessionState,
    SessionStats,
};
#[cfg(feature = "development")]
use crate::fault::Kind;
use crate::frame_sink::Stages;
use crate::quality::sender::Sender;
use crate::quality::status::Facts;
use crate::quality::store::{self, Loaded, Store};
use rdx_devices::quality::{host_key, Identity};
use rdx_devices::settings::{BitrateNetwork, ViewerSettings};
use rdx_input::quality::{self as wire, Report, Request, TailscaleRoute};
use rdx_session::{Error, Route, SendReceipt, FEATURE_QUALITY};
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// How long the saved settings may take to read before the session starts without them.
const LOAD_WAIT: Duration = Duration::from_secs(2);
/// How often the platform is asked whether the network is costly, for the requests.
const NETWORK_INTERVAL: Duration = Duration::from_secs(1);
/// How long a session that ends waits for its settings to be saved.
const SAVE_WAIT: Duration = Duration::from_secs(1);
/// The stage times are in microseconds; a report carries units of 100 µs.
const REPORT_UNIT_US: u32 = 100;

/// What a blocking task of the quality controls came back with.
pub(super) enum Done {
    /// The host's settings, and where they are kept; None where the shell keeps none, or
    /// its code panicked.
    Loaded(Option<(Arc<Store>, Loaded)>),
    Saved(io::Result<()>),
    /// None when the shell's code panicked.
    Network(Option<NetworkPath>),
}

/// The quality controls as the session's thread holds them.
pub(super) struct QualityLane {
    /// What `StartOptions` asked for: the flags, and whether nothing is remembered.
    flags: Option<QualitySettings>,
    forgets: bool,
    /// The viewer's saved choices, read with the host's settings, for their bitrate ceilings;
    /// None leaves the ceiling to the host, and so does a session with flags, whose settings
    /// are what it asked for.
    viewer: Option<ViewerSettings>,
    /// The viewer's saved frame-rate cap; 0 leaves it to the host, as None above.
    frame_rate_cap: u8,
    /// The network whose ceiling the last request asked for, and the bitrate it asked: a
    /// request that would ask another goes out at once.
    asked: Option<(BitrateNetwork, u32)>,
    /// The viewer's saved frame-rate cap the last request asked for: a cap change (such as
    /// saved viewer settings finishing their load) goes out at once instead of waiting for the
    /// 1 s report interval, while user slider changes (`settings.max_fps`) stay throttled by
    /// `sender`.
    asked_frame_rate_cap: Option<u8>,
    sender: Sender,
    /// The request that is being written. No other is given to the lane meanwhile.
    receipt: Option<SendReceipt>,
    /// The control lane would not carry a request: none is sent again.
    is_refused: bool,
    /// Since when the saved settings are read. None once they were, or were given up on.
    loading_since: Option<Duration>,
    /// Where the host's settings are kept. None where nothing is saved.
    store: Option<Arc<Store>>,
    is_saving: bool,
    /// The file cannot be read, so nothing is saved to it this session.
    is_save_refused: bool,
    network: Option<NetworkPath>,
    network_due_at: Duration,
    is_reading_network: bool,
    /// The stage times since the last report.
    stages: Stages,
    /// When the last request went out, and the decoded and presented counts then.
    report_base: Option<(Duration, u64, u64)>,
    /// When the first frame of the session was presented, on the core's clock.
    pub first_presented_us: Option<i64>,
    /// When an attempt last ended through `loss_storm`, `no_video` or `liveness_timeout`.
    pub harmful_recovery_at_us: Option<i64>,
    pub done: mpsc::UnboundedReceiver<Done>,
    done_from: mpsc::UnboundedSender<Done>,
}

impl QualityLane {
    pub(super) fn new(flags: Option<QualitySettings>, forgets: bool) -> Self {
        let (done_from, done) = mpsc::unbounded_channel();
        Self {
            flags,
            forgets,
            viewer: None,
            frame_rate_cap: 0,
            asked: None,
            asked_frame_rate_cap: None,
            sender: Sender::default(),
            receipt: None,
            is_refused: false,
            loading_since: None,
            store: None,
            is_saving: false,
            is_save_refused: false,
            network: None,
            network_due_at: Duration::ZERO,
            is_reading_network: false,
            stages: Stages::default(),
            report_base: None,
            first_presented_us: None,
            harmful_recovery_at_us: None,
            done,
            done_from,
        }
    }

    /// A request is being written.
    pub(super) fn is_writing(&self) -> bool {
        self.receipt.is_some()
    }

    /// Forces the next `read_network` check immediately (e.g. after an OS path change).
    pub(super) fn refresh_network_now(&mut self, now: Duration) {
        self.network_due_at = now;
    }
}

impl Running {
    fn has_quality(&self) -> bool {
        self.session.features().contains(FEATURE_QUALITY)
    }

    /// The host answered: the status says whether it takes quality settings, and the saved
    /// ones are read on a blocking task.
    pub(super) fn start_quality(&mut self, now: Duration) {
        self.shared.quality_admitted(self.has_quality());
        let services = self.services.clone();
        let identity = self.session.peer_identity().clone();
        let done = self.quality.done_from.clone();
        self.quality.loading_since = Some(now);
        tokio::task::spawn_blocking(move || {
            let read = catch_unwind(AssertUnwindSafe(|| {
                let root = services.settings_root()?;
                let key = host_key(Identity::from(&identity));
                let store = Store::new(PathBuf::from(root), key);
                let loaded = store.load();
                Some((Arc::new(store), loaded))
            }));
            let _ = done.send(Done::Loaded(read.ok().flatten()));
        });
    }

    /// A blocking task of the quality controls came back.
    pub(super) fn on_quality_done(&mut self, done: Done) {
        match done {
            Done::Loaded(loaded) => self.quality_loaded(loaded),
            Done::Saved(saved) => {
                self.quality.is_saving = false;
                if let Err(error) = saved {
                    self.save_failed(&error);
                }
            }
            Done::Network(path) => {
                self.quality.is_reading_network = false;
                self.quality.network = path.or(self.quality.network);
                let is_metered = self.quality.network.is_some_and(|path| {
                    path.class == InterfaceClass::Cellular
                        || path.is_expensive
                        || path.is_constrained
                });
                self.audio.set_metered(&self.shared, is_metered);
                self.mic.set_metered(is_metered);
            }
        }
    }

    fn quality_loaded(&mut self, loaded: Option<(Arc<Store>, Loaded)>) {
        let (store, loaded) = loaded.unzip();
        // A reading that came too late settles nothing: the session started without it.
        // What is chosen from here on is still saved.
        if self.quality.loading_since.take().is_some() {
            self.resolve_quality(loaded.as_ref());
        }
        if store.is_none() {
            let line = "quality settings are not kept for this session";
            self.shared
                .log
                .notice(LogCategory::Session, line.to_owned());
        }
        self.quality.store = store;
    }

    fn resolve_quality(&mut self, loaded: Option<&Loaded>) {
        // The same precedence as the settings': the flags, else what is saved, else default
        // viewer ceilings (0 on LAN/remote, 8 Mbps on metered/cellular) so shells without a
        // settings folder (such as iOS) still enforce the metered cellular ceiling.
        (self.quality.viewer, self.quality.frame_rate_cap) = match (self.quality.flags, loaded) {
            (None, Some(loaded)) => (Some(loaded.viewer), loaded.viewer.frame_rate_cap),
            (None, None) => (Some(ViewerSettings::default()), 0),
            (Some(_), _) => (None, 0),
        };
        let start = store::starting(self.quality.flags, self.quality.forgets, loaded);
        self.shared.quality_resolved(start);
    }

    /// A save failed. A file that cannot be read is left as it is, and nothing is saved to
    /// it again in this session; any other failure is tried at the next change.
    fn save_failed(&mut self, error: &io::Error) {
        if error.kind() == io::ErrorKind::InvalidData {
            self.quality.is_save_refused = true;
            let line = "the quality settings file cannot be read: nothing is saved to it";
            self.shared.log.error(LogCategory::Session, line.to_owned());
            return;
        }
        let line = format!("the quality settings were not saved: {:?}", error.kind());
        self.shared.log.error(LogCategory::Session, line);
    }

    /// What of the quality controls is due at `now`. `Err` when the connection ended under
    /// a write.
    pub(super) fn quality_due(&mut self, now: Duration) -> Result<(), Error> {
        if self
            .quality
            .loading_since
            .is_some_and(|since| now >= since + LOAD_WAIT)
        {
            self.quality.loading_since = None;
            let line = "the saved quality settings took too long to read";
            self.shared
                .log
                .notice(LogCategory::Session, line.to_owned());
            self.resolve_quality(None);
        }
        self.read_network(now);
        self.save_quality();
        self.send_quality(now)
    }

    /// Asks the platform whether the network is costly, on a blocking task, once a second
    /// while the host takes requests.
    fn read_network(&mut self, now: Duration) {
        let lane = &mut self.quality;
        if !self.session.features().contains(FEATURE_QUALITY)
            || lane.is_reading_network
            || now < lane.network_due_at
        {
            return;
        }
        lane.network_due_at = now + NETWORK_INTERVAL;
        lane.is_reading_network = true;
        let (services, done) = (self.services.clone(), lane.done_from.clone());
        tokio::task::spawn_blocking(move || {
            let path = catch_unwind(AssertUnwindSafe(|| services.network_path())).ok();
            let _ = done.send(Done::Network(path));
        });
    }

    /// Saves what is to be saved for the host, on a blocking task, one save at a time.
    fn save_quality(&mut self) {
        let lane = &mut self.quality;
        if lane.is_saving || lane.is_save_refused {
            return;
        }
        let Some(store) = lane.store.clone() else {
            return;
        };
        let Some(saved) = self.shared.quality_take_save() else {
            return;
        };
        lane.is_saving = true;
        let done = lane.done_from.clone();
        tokio::task::spawn_blocking(move || {
            let saved = catch_unwind(AssertUnwindSafe(|| store.save(saved)));
            let saved = saved.unwrap_or_else(|_| Err(io::Error::other("the save panicked")));
            let _ = done.send(Done::Saved(saved));
        });
    }

    /// Gives the control lane the request that is due: the settings when they changed, at
    /// most every 250 ms, and once a second for the report.
    fn send_quality(&mut self, now: Duration) -> Result<(), Error> {
        if let Some(receipt) = &mut self.quality.receipt {
            if receipt.try_complete()?.is_some() {
                self.quality.receipt = None;
            }
        }
        if self.quality.receipt.is_some()
            || self.quality.is_refused
            || self.quality.loading_since.is_some()
            || !self.has_quality()
        {
            return Ok(());
        }
        let Some((settings, serial)) = self.shared.quality_wanted() else {
            return Ok(());
        };
        let asked = self.asked_bitrate(settings.max_bitrate_kbps);
        let asked_fps = store::asked_fps(settings.max_fps, self.quality.frame_rate_cap);
        if !self.quality.sender.is_due(serial, now)
            && self.quality.asked == Some(asked)
            && self.quality.asked_frame_rate_cap == Some(self.quality.frame_rate_cap)
        {
            return Ok(());
        }
        let (report, counts) = self.report(now);
        let network = self.quality.network;
        let request = Request {
            manual: settings.mode == QualityMode::Manual,
            network_expensive: network.is_some_and(|path| path.is_expensive),
            network_constrained: network.is_some_and(|path| path.is_constrained),
            sound_may_reduce: settings.reduce_audio,
            serial,
            scale_permille: settings.scale_permille,
            priority: settings.priority,
            max_fps: asked_fps,
            max_bitrate_kbps: asked.1,
            report,
        };
        let Ok(message) = wire::encode_request(request) else {
            // The facade lets no such settings in: this is the core's own bug. Nothing is
            // sent, and the same request is not tried before its time comes again.
            let line = "a quality request outside the wire's ranges was not sent";
            self.shared
                .log
                .repeating(LogLevel::Error, LogCategory::Session, line, now);
            self.quality.sender.sent(serial, now);
            return Ok(());
        };
        // Pending from before the request can reach the host, so no reader sees it sent and
        // not pending. A lane that stays full leaves it pending and the request due.
        self.shared.quality_sent();
        match self.session.enqueue_control(&message) {
            Ok(Some(receipt)) => self.quality.receipt = Some(receipt),
            // A full lane: the request stays due.
            Ok(None) => return Ok(()),
            Err(error) => {
                self.not_carried(error, "control")?;
                self.quality.is_refused = true;
                self.shared.quality_refused();
                return Ok(());
            }
        }
        self.quality.sender.sent(serial, now);
        self.note_asked(asked);
        self.quality.asked_frame_rate_cap = Some(self.quality.frame_rate_cap);
        self.quality.report_base = Some((now, counts.0, counts.1));
        self.quality.stages.clear();
        Ok(())
    }

    /// The network the session is on now and the bitrate a request asks for there: the lower
    /// of `host_kbps`, the limit of the session's settings, and the saved ceiling of that
    /// network.
    fn asked_bitrate(&self, host_kbps: u32) -> (BitrateNetwork, u32) {
        let path = self
            .attempt
            .as_ref()
            .and_then(|attempt| attempt.endpoint.selected_path());
        let network =
            store::bitrate_network(path, self.route.is_tailscale_session, self.quality.network);
        let ceiling = self
            .quality
            .viewer
            .map_or(0, |viewer| viewer.bitrate_ceiling_kbps(network));
        (network, store::asked_bitrate(host_kbps, ceiling))
    }

    /// A request asked `asked`. The log hears when the network whose ceiling is asked changes.
    fn note_asked(&mut self, asked: (BitrateNetwork, u32)) {
        let before = self.quality.asked.replace(asked);
        if before.map(|(network, _)| network) != Some(asked.0) {
            let line = format!(
                "asking the {} network's bitrate ceiling: {} kbps",
                asked.0.word(),
                asked.1
            );
            self.shared.log.notice(LogCategory::Session, line);
        }
    }

    /// The receive report since the last request, while an attempt presents, and the
    /// decoded and presented counts now.
    fn report(&mut self, now: Duration) -> (Option<Report>, (u64, u64)) {
        // Read in the order the samples read them: presented before decoded.
        let presented = self.shared.frames.presented();
        let decoded = self.shared.frames.picture().decoded;
        self.shared.frames.drain_stages(&mut self.quality.stages);
        let is_presenting = self
            .attempt
            .as_ref()
            .is_some_and(|attempt| attempt.end.is_none() && attempt.presenting_since.is_some());
        let base = self.quality.report_base.filter(|_| is_presenting);
        let tailscale_route = self.report_route();
        let report = base.map(|(since, decoded_then, presented_then)| {
            let count = |now: u64, then: u64| saturate(now.saturating_sub(then));
            let interval_ms = now.saturating_sub(since).as_millis();
            Report {
                display_refresh_hz: self.shared.frames.display_refresh_hz(),
                tailscale_route,
                decode_p90: p90_units(&mut self.quality.stages.decode_us),
                present_p90: p90_units(&mut self.quality.stages.present_us),
                frames_decoded: count(decoded, decoded_then),
                frames_presented: count(presented, presented_then),
                interval_ms: u16::try_from(interval_ms).unwrap_or(u16::MAX),
            }
        });
        (report, (decoded, presented))
    }

    /// The tunnel's route to the host, as a report carries it. In a `development` build the
    /// `route` fault names it.
    fn report_route(&self) -> TailscaleRoute {
        #[cfg(feature = "development")]
        if let Some(fault) = self
            .shared
            .dev
            .faults
            .active(Kind::Route, std::time::Instant::now())
        {
            return crate::fault::route_of(fault);
        }
        match self.session.tailscale_path().map(|path| path.route) {
            Some(Route::Direct) => TailscaleRoute::Direct,
            Some(Route::Relayed { .. }) => TailscaleRoute::Relayed,
            Some(Route::PeerRelay) => TailscaleRoute::PeerRelay,
            Some(Route::Unknown) | None => TailscaleRoute::Unknown,
        }
    }

    /// When something of the quality controls is due next without a wake.
    pub(super) fn quality_due_at(&self, now: Duration) -> Option<Duration> {
        let lane = &self.quality;
        let load = lane.loading_since.map(|since| since + LOAD_WAIT);
        let has_quality = self.has_quality();
        let network = (has_quality && !lane.is_reading_network).then_some(lane.network_due_at);
        let is_sendable = has_quality
            && lane.receipt.is_none()
            && !lane.is_refused
            && lane.loading_since.is_none();
        let request = self
            .shared
            .quality_wanted()
            .filter(|_| is_sendable)
            // One that could not be given to a full lane is tried again soon.
            .map(|(settings, serial)| {
                let asked = self.asked_bitrate(settings.max_bitrate_kbps);
                let changed = lane.asked != Some(asked)
                    || lane.asked_frame_rate_cap != Some(lane.frame_rate_cap);
                let due = if changed {
                    Duration::ZERO
                } else {
                    lane.sender.due_at(serial)
                };
                due.max(now + RECEIPT_POLL)
            });
        [load, network, request].into_iter().flatten().min()
    }

    /// A QUALITY_STATE from the host, beyond the bound of signals a second or not: a state
    /// is small, and the newest is the one that counts. `Some` when it ends the session.
    pub(super) fn on_quality_state(
        &mut self,
        message: &[u8],
        now: Duration,
        is_within_bound: bool,
    ) -> Option<SessionState> {
        // The session lets one through only where both ends settled `quality`.
        if !self.has_quality() {
            return Some(BROKEN);
        }
        let Ok(state) = wire::decode_state(message) else {
            let line = "the host sent a quality state this viewer cannot read";
            self.shared.log.error(LogCategory::Session, line.to_owned());
            return Some(BROKEN);
        };
        if !is_within_bound {
            let line = "quality states arrived faster than they are read";
            self.shared
                .log
                .repeating(LogLevel::Notice, LogCategory::Session, line, now);
        }
        let is_new = self.shared.quality_state(state, now);
        #[cfg(feature = "development")]
        if is_new {
            let record = crate::journal::quality_record(&state);
            self.shared.dev.record("quality", record);
        }
        #[cfg(not(feature = "development"))]
        let _ = is_new;
        None
    }

    /// The notice's tick, with the numbers just sampled; the numbers gain what the host's
    /// newest state says.
    pub(super) fn quality_sampled(&self, stats: &mut SessionStats) {
        self.shared.quality_fill(stats);
        let route = self.report_route();
        let facts = Facts {
            now_us: clock::now_us(),
            first_presented_us: self.quality.first_presented_us,
            harmful_recovery_at_us: self.quality.harmful_recovery_at_us,
            picture_delay_p50_us: stats.picture_delay_us,
            loss_fraction: stats.loss_fraction,
            is_relayed: matches!(route, TailscaleRoute::Relayed | TailscaleRoute::PeerRelay),
        };
        let view = match self.has_viewport {
            true => self.shared.viewport().wanted_size(),
            false => None,
        };
        self.shared.quality_tick(facts, view);
    }

    /// The session ends: nothing more is sent, a notice shown is withdrawn, and what is to
    /// be saved is, for no longer than [`SAVE_WAIT`].
    pub(super) async fn finish_quality(&mut self) {
        self.shared.quality_over();
        let until = clock::now() + SAVE_WAIT;
        loop {
            self.save_quality();
            if !self.quality.is_saving {
                return;
            }
            let left = until.saturating_sub(clock::now());
            match tokio::time::timeout(left, self.quality.done.recv()).await {
                Ok(Some(done)) => self.on_quality_done(done),
                _ => {
                    let line = "the quality settings were not saved before the session ended";
                    self.shared
                        .log
                        .notice(LogCategory::Session, line.to_owned());
                    return;
                }
            }
        }
    }
}

fn saturate(count: u64) -> u16 {
    u16::try_from(count).unwrap_or(u16::MAX)
}

/// The 90th percentile of `samples` in microseconds, in units of 100 µs, saturating; 0 with
/// none.
fn p90_units(samples: &mut [u32]) -> u16 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let at = (samples.len() * 9).div_ceil(10) - 1;
    u16::try_from(samples[at] / REPORT_UNIT_US).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::p90_units;

    #[test]
    fn a_report_takes_the_90th_percentile_in_units_of_100_us() {
        assert_eq!(p90_units(&mut []), 0);
        assert_eq!(p90_units(&mut [450]), 4);
        let mut ten: Vec<u32> = (1..=10).rev().map(|n| n * 1000).collect();
        assert_eq!(p90_units(&mut ten), 90, "the ninth of ten");
        assert_eq!(p90_units(&mut [u32::MAX]), u16::MAX);
    }
}
