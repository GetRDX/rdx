//! The session thread's part of Direct v2 microphone forwarding
//! (`docs/superpowers/specs/2026-12-17-microphone-forwarding-design.md`):
//! - Tracks whether `FEATURE_MICROPHONE` was settled at admission.
//! - Handles `0x8d` `MIC_STATE` control messages from the host (failing closed with `BROKEN` if
//!   unsettled or malformed).
//! - Sends `0x49` `MIC_REQUEST` control messages when desired viewer state changes.
//! - Spawns/stops the dedicated non-RT [`MicEncoderWorker`] ONLY while `MIC_STATE::Active`,
//!   `wanted == true`, and the Direct v2 attempt has a ready [`MicSendHandle`].
//! - Resets microphone OFF on reconnect, Direct attempt end, display switch, host refusal/pause,
//!   and session end.

use super::{Running, BROKEN};
use crate::facade::{LogCategory, LogLevel, SessionState, SessionStats};
use crate::mic::{self, MicEncoderWorker, StickyReason};
use crate::shared::{Shared, Told};
use rdx_direct_audio::MicCodec;
use rdx_direct_media::viewer::{MicSendHandle, ViewerEndpoint};
use rdx_input::mic::{decode_state, encode_request, MicHostState, MicRequest, MicState};
use rdx_session::{Error, SendReceipt};
use std::time::Duration;

/// Enable Opus DTX when host target bitrate drops below 1 Mbps (or link is metered/cellular).
const LOW_BANDWIDTH_DTX_BPS: u64 = 1_000_000;

/// Direct v2 microphone lane owned exclusively by the session thread.
pub(super) struct MicLane {
    is_settled: bool,
    host: Option<MicState>,
    last_sent: Option<MicRequest>,
    receipt: Option<SendReceipt>,
    attempt: Option<u32>,
    sender: Option<MicSendHandle>,
    worker: Option<MicEncoderWorker>,
    is_metered: bool,
    low_bandwidth: bool,
    loss_fraction: f64,
    mark: Option<(Duration, u64)>,
    bitrate_bps: Option<u64>,
}

impl MicLane {
    pub(super) fn new(is_settled: bool) -> Self {
        Self {
            is_settled,
            host: None,
            last_sent: None,
            receipt: None,
            attempt: None,
            sender: None,
            worker: None,
            is_metered: false,
            low_bandwidth: false,
            loss_fraction: 0.0,
            mark: None,
            bitrate_bps: None,
        }
    }

    pub(super) fn is_writing(&self) -> bool {
        self.receipt.is_some()
    }

    fn want_dtx(&self) -> bool {
        self.is_metered || self.low_bandwidth
    }

    pub(super) fn set_metered(&mut self, is_metered: bool) {
        self.is_metered = is_metered;
        if let Some(worker) = &self.worker {
            worker.set_dtx(self.want_dtx());
        }
    }

    /// Captures the lock-free `MicSendHandle` for the newly validated Direct v2 attempt.
    pub(super) fn attempt_active(&mut self, attempt: u32, endpoint: &ViewerEndpoint) {
        if !self.is_settled {
            return;
        }
        self.attempt = Some(attempt);
        self.sender = Some(endpoint.mic_sender());
    }

    /// Direct attempt ended or retired: immediately stops the encoder worker, drops its
    /// `MicSendHandle` BEFORE `endpoint` is dropped, and resets mic OFF so reconnects never
    /// resume with a hot microphone.
    pub(super) fn attempt_ended(&mut self, shared: &Shared, attempt: u32) {
        if self.attempt == Some(attempt) || self.attempt.is_none() {
            self.stop_worker(false);
            self.attempt = None;
            self.sender = None;
            shared.mic.force_off(Some(StickyReason::TurnedOffReconnect));
            self.tell(shared);
        }
    }

    /// Display switch began: viewer mic defaults OFF on display switch.
    pub(super) fn on_display_switch(&mut self, shared: &Shared) {
        if !self.is_settled {
            return;
        }
        let had_worker = self.worker.is_some();
        self.stop_worker(had_worker);
        shared.mic.force_off(None);
        self.tell(shared);
    }

    /// Signaling connection lost before rejoin: stop worker, drop sender, reset mic OFF with
    /// `TurnedOffReconnect` if it was active/starting.
    pub(super) fn lose_host(&mut self, shared: &Shared) {
        self.stop_worker(false);
        self.attempt = None;
        self.sender = None;
        self.host = None;
        self.last_sent = None;
        self.receipt = None;
        shared.mic.force_off(Some(StickyReason::TurnedOffReconnect));
        self.tell(shared);
    }

    /// Session ended cleanly or failed: stop worker and report `Unavailable`.
    pub(super) fn finish(&mut self, shared: &Shared) {
        let had_worker = self.worker.is_some();
        self.stop_worker(had_worker);
        self.attempt = None;
        self.sender = None;
        self.host = None;
        self.last_sent = None;
        self.receipt = None;
        self.is_settled = false;
        shared.mic.force_off(None);
        self.tell(shared);
    }

    /// Samples mic counters and updates adaptive DTX/FEC knobs on the active encoder worker.
    pub(super) fn sampled(
        &mut self,
        shared: &Shared,
        stats: &mut SessionStats,
        now: Duration,
        is_reported: bool,
    ) {
        if !self.is_settled {
            return;
        }
        if let Some(loss) = stats.loss_fraction {
            self.loss_fraction = loss;
        }
        self.low_bandwidth = stats
            .host_target_bitrate_bps
            .is_some_and(|bps| bps > 0 && bps < LOW_BANDWIDTH_DTX_BPS);
        if let Some(worker) = &self.worker {
            worker.set_dtx(self.want_dtx());
            worker.set_loss_fraction(self.loss_fraction);
        }
        let snap = shared.mic.stats().snapshot();
        if self.mark.is_none() {
            self.mark = Some((now, snap.bytes_sent));
        }
        if is_reported {
            self.bitrate_bps = self.mark.and_then(|(at, before)| {
                let seconds = now.saturating_sub(at).as_secs_f64();
                let bits = snap.bytes_sent.saturating_sub(before) as f64 * 8.0;
                (seconds > 0.0).then_some((bits / seconds) as u64)
            });
            self.mark = Some((now, snap.bytes_sent));
        }
        stats.mic_packets_sent = Some(snap.packets_sent);
        stats.mic_packets_dropped = Some(snap.packets_dropped);
        stats.mic_bitrate_sent_bps = self.bitrate_bps;
        stats.mic_aec_active = Some(snap.aec_active);
    }

    fn stop_worker(&mut self, emit_pause: bool) {
        if let Some(worker) = self.worker.take() {
            worker.stop(emit_pause);
        }
    }

    fn sync_worker(&mut self, shared: &Shared) {
        let desired = shared.mic.desired();
        let host_active = self
            .host
            .is_some_and(|host| host.state == MicHostState::Active);
        let should_run = self.is_settled
            && desired.wanted
            && host_active
            && self.sender.as_ref().is_some_and(MicSendHandle::is_ready);
        if !should_run {
            let emit_pause =
                self.worker.is_some() && self.sender.as_ref().is_some_and(MicSendHandle::is_ready);
            self.stop_worker(emit_pause);
            return;
        }
        let codec = if desired.prefer_10ms && self.host.is_some_and(|host| host.flags.accepts_10ms)
        {
            MicCodec::OpusMono10ms
        } else {
            MicCodec::OpusMono20ms
        };
        if let Some(worker) = &self.worker {
            if worker.codec() == codec {
                worker.set_dtx(self.want_dtx());
                worker.set_loss_fraction(self.loss_fraction);
                return;
            }
            self.stop_worker(false);
        }
        let Some(sender) = self.sender.clone() else {
            return;
        };
        match MicEncoderWorker::spawn(
            shared.mic.input().clone(),
            sender,
            shared.mic.stats().clone(),
            codec,
            self.want_dtx(),
            self.loss_fraction,
        ) {
            Ok(worker) => self.worker = Some(worker),
            Err(()) => {
                shared.log.error(
                    LogCategory::Audio,
                    "microphone encoder thread could not be started".to_owned(),
                );
                shared.mic.force_off(None);
            }
        }
    }

    pub(super) fn tell(&self, shared: &Shared) {
        let state = mic::ui_state_of(self.is_settled, self.host, shared.mic.desired());
        if let Some(watchers) = shared.mic.set_state(state) {
            #[cfg(feature = "development")]
            shared.dev.record("mic", crate::journal::mic_record(state));
            shared.tell(Told::Mic(state, watchers));
        }
    }
}

impl Running {
    /// Handles `0x8d` `MIC_STATE` from the host. Fails closed (`BROKEN`) when `microphone` was
    /// not settled or the message is malformed.
    pub(super) fn on_mic_state(
        &mut self,
        message: &[u8],
        now: Duration,
        is_within_bound: bool,
    ) -> Option<SessionState> {
        if !self.mic.is_settled {
            let line = "the host sent a microphone state in a session without microphone";
            self.shared.log.error(LogCategory::Audio, line.to_owned());
            return Some(BROKEN);
        }
        let Ok(state) = decode_state(message) else {
            let line = "the host sent a microphone state this viewer cannot read";
            self.shared.log.error(LogCategory::Audio, line.to_owned());
            return Some(BROKEN);
        };
        if !is_within_bound {
            let line = "microphone states arrived faster than they are read";
            self.shared
                .log
                .repeating(LogLevel::Notice, LogCategory::Audio, line, now);
        }
        self.mic.host = Some(state);
        // Any host refusal or pause clears wanted=false so mic never auto-resumes unexpectedly,
        // and records Off as already synced so we do not bounce a redundant MIC_REQUEST::Off
        // back to the host and erase a host-pushed Paused/DriverMissing/HostOff state.
        if matches!(
            state.state,
            MicHostState::HostOff
                | MicHostState::DriverMissing
                | MicHostState::DriverError
                | MicHostState::Paused
                | MicHostState::Disallowed
        ) {
            let had_worker = self.mic.worker.is_some();
            self.mic.stop_worker(had_worker);
            self.shared.mic.force_off(None);
            self.mic.last_sent = Some(self.shared.mic.desired().request());
        }
        self.mic.sync_worker(&self.shared);
        self.mic.tell(&self.shared);
        None
    }

    /// Reconciles the microphone encoder worker, sends `0x49` `MIC_REQUEST` when desired state
    /// changed, and emits any [`MicUiState`] update.
    pub(super) fn mic_due(&mut self) -> Result<(), Error> {
        if !self.mic.is_settled {
            self.mic.tell(&self.shared);
            return Ok(());
        }
        super::display_lane::complete(&mut self.mic.receipt)?;
        // Stop/emit 3× FLAG_PAUSE BEFORE sending MIC_REQUEST::Off so the host receives the
        // smooth ramp-out pause packets before closing takes_mic.
        self.mic.sync_worker(&self.shared);
        if self.mic.receipt.is_none() {
            let desired = self.shared.mic.desired();
            let request = desired.request();
            let should_send = match self.mic.last_sent {
                None => desired.wanted,
                Some(prev) => prev != request,
            };
            if should_send {
                match encode_request(request) {
                    Ok(bytes) => match self.session.enqueue_control(&bytes) {
                        Ok(Some(receipt)) => {
                            self.mic.receipt = Some(receipt);
                            self.mic.last_sent = Some(request);
                        }
                        Ok(None) => {}
                        Err(error) => self.not_carried(error, "control")?,
                    },
                    Err(_) => self.not_carried(Error::InvalidProtocol, "control")?,
                }
            }
        }
        self.mic.tell(&self.shared);
        Ok(())
    }
}
