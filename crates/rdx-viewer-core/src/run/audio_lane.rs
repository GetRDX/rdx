//! The session thread's part of the sound (`docs/superpowers/specs/2026-10-07-direct-audio-design.md`,
//! §6 and §7): which endpoint takes the session's AUDIO, when a buffer is made and dropped,
//! what an AUDIO_STATE does, the rule that stops the lane, the state the shell is told and
//! the numbers.
//!
//! Only a session whose settled list holds `audio` has sound. Each endpoint of such a session
//! is given the AUDIO callback before its offer. Each attempt, and each start of the shell's
//! output during one, gets a fresh buffer with a fresh queue and decoder, made here; without
//! a started output no queue is fed, so the frames are counted by the endpoint and dropped.
//! Every buffer the render gave back, or never took, is dropped here, never on the device's
//! callback.

use super::{Running, BROKEN};
use crate::audio::{self, Facts, Heard, Played, Rejects};
use crate::clock;
use crate::facade::{
    AudioOutputState, LogCategory, LogLevel, SessionState, SessionStats, SoundPoint,
};
use crate::shared::{Shared, Told};
use rdx_direct_audio::queue::queue;
use rdx_direct_audio::{Buffer, BufferStats, Decoder, PlayoutTarget, Producer};
use rdx_direct_media::viewer::{ViewerEndpoint, ViewerStats};
use rdx_input::audio::{decode_state, HostAudioState};
use std::time::Duration;

/// The sound as the session's thread holds it.
pub(super) struct AudioLane {
    is_settled: bool,
    /// Saved audio delay target used on unmetered links.
    base_target: PlayoutTarget,
    /// Active playout target (`PlayoutTarget::cellular()` on metered/cellular links, else `base_target`).
    target: PlayoutTarget,
    is_metered: bool,
    /// The lane stopped for the session: the decoder refused ten frames in a second, or none
    /// could be made.
    is_failed: bool,
    /// The host's newest AUDIO_STATE; sending until one says otherwise.
    host: HostAudioState,
    /// The attempt whose endpoint takes the session's sound.
    attempt: Option<u32>,
    /// The shell's word on its output that the lane last went by.
    output: AudioOutputState,
    /// Buffers made: the serial of the newest.
    made: u64,
    /// The numbers of the buffers that were dropped, summed.
    totals: BufferStats,
    rejects: Rejects,
    /// AUDIO packets and their bytes of the attempts that ended.
    ended: (u64, u64),
    /// When the bitrate's interval began (the last report, or the first sample) and the packet
    /// bytes then.
    mark: Option<(Duration, u64)>,
    bitrate_bps: Option<u64>,
    /// The frames a full queue refused that the log was told of.
    refused_told: u64,
}

impl AudioLane {
    pub(super) fn new(is_settled: bool, target: PlayoutTarget) -> Self {
        Self {
            is_settled,
            base_target: target,
            target,
            is_metered: false,
            is_failed: false,
            host: HostAudioState::Sending,
            attempt: None,
            output: AudioOutputState::Stopped,
            made: 0,
            totals: BufferStats::default(),
            rejects: Rejects::default(),
            ended: (0, 0),
            mark: None,
            bitrate_bps: None,
            refused_told: 0,
        }
    }

    /// Switches playout buffering between [`PlayoutTarget::cellular`] on cellular/metered links
    /// and the saved target on unmetered links.
    pub(super) fn set_metered(&mut self, shared: &Shared, is_metered: bool) {
        if self.is_metered == is_metered {
            return;
        }
        self.is_metered = is_metered;
        let next = if is_metered {
            PlayoutTarget::cellular()
        } else {
            self.base_target
        };
        if next != self.target {
            self.target = next;
            if self.is_settled
                && !self.is_failed
                && self.output == AudioOutputState::Started
                && self.attempt.is_some()
            {
                self.feed(shared);
            }
        }
    }

    /// A new endpoint, before its offer: in a session that settled `audio` it takes the
    /// session's AUDIO, and its attempt gets a buffer of its own.
    pub(super) fn listen_on(&mut self, shared: &Shared, endpoint: &ViewerEndpoint, attempt: u32) {
        if !self.is_settled {
            return;
        }
        if endpoint
            .enable_audio(shared.sound.listener(attempt))
            .is_err()
        {
            // Refused only after the offer, on version 1 and a second time: this core's own
            // bug. The attempt goes on without its sound.
            let line = format!("attempt {attempt}: its endpoint did not take the sound");
            shared.log.error(LogCategory::Audio, line);
            return;
        }
        self.attempt = Some(attempt);
        self.feed(shared);
    }

    /// The attempt that took the session's sound ended, with these final numbers.
    pub(super) fn attempt_ended(&mut self, shared: &Shared, attempt: u32, stats: &ViewerStats) {
        self.ended.0 += stats.audio_packets_received;
        self.ended.1 += stats.audio_bytes_received;
        if self.attempt == Some(attempt) {
            self.attempt = None;
            self.feed(shared);
        }
    }

    /// Has the receive thread note the AUDIO of the attempt that takes the sound, and hands
    /// it the queue of a fresh buffer while the shell's output is started and the lane runs;
    /// no queue otherwise, and the packets are still noted, for the state and the numbers.
    fn feed(&mut self, shared: &Shared) {
        let is_fed = !self.is_failed && self.output == AudioOutputState::Started;
        let producer = match self.attempt {
            Some(_) if is_fed => self.make_buffer(shared),
            _ => None,
        };
        let replaced = shared.sound.feed(self.attempt.unwrap_or(0), producer);
        // Its buffer is the render's to let go of, and comes back by `collect`.
        drop(replaced);
    }

    /// A buffer for the render, and its queue for the receive thread.
    fn make_buffer(&mut self, shared: &Shared) -> Option<Producer> {
        let Ok(decoder) = Decoder::new() else {
            self.is_failed = true;
            let line = "no sound decoder could be made: the sound stopped".to_owned();
            shared.log.error(LogCategory::Audio, line);
            return None;
        };
        let (producer, consumer) = queue();
        let buffer = Buffer::new(consumer, decoder, self.target);
        self.made += 1;
        let serial = self.made;
        shared.sound.adopt(serial, buffer.control());
        let played = Box::new(Played { serial, buffer });
        let let_go = shared.sound.output.publish(played);
        self.let_go(shared, let_go.into_iter().flatten());
        Some(producer)
    }

    /// Drops buffers the render is done with, here and not on its callback: a buffer frees
    /// its decoder. Their final numbers go into the totals.
    fn let_go(&mut self, shared: &Shared, buffers: impl IntoIterator<Item = Box<Played>>) {
        for played in buffers {
            audio::add(&mut self.totals, &played.buffer.stats());
            shared.sound.forget(played.serial);
            drop(played);
        }
    }

    /// What the facade's calls left: buffers to drop, and a new word on the output.
    pub(super) fn due(&mut self, shared: &Shared) {
        if !self.is_settled {
            return;
        }
        self.let_go(shared, shared.sound.output.collect());
        let output = shared.sound.output_state();
        if output != self.output {
            self.output = output;
            self.feed(shared);
        }
        self.tell(shared, clock::now_us());
    }

    /// Decides the state and tells the shell of a change.
    fn tell(&self, shared: &Shared, now_us: i64) {
        let heard = shared.sound.heard();
        let state = audio::state_of(Facts {
            is_settled: self.is_settled,
            is_failed: self.is_failed,
            output: self.output,
            host: self.host,
            is_sounding: audio::is_sounding(&heard, now_us),
        });
        if !shared.sound.set_state(state) {
            return;
        }
        #[cfg(feature = "development")]
        shared
            .dev
            .record("audio", crate::journal::audio_record(state));
        shared.tell(Told::Audio(state));
    }

    /// The numbers of sound, at each sample, and the rule of ten refusals a second.
    /// `endpoint` is the running attempt's; with `is_reported` the bitrate is taken over the
    /// interval since the last report.
    pub(super) fn sampled(
        &mut self,
        shared: &Shared,
        stats: &mut SessionStats,
        endpoint: Option<&ViewerStats>,
        now: Duration,
        is_reported: bool,
    ) {
        if !self.is_settled {
            return;
        }
        self.let_go(shared, shared.sound.output.collect());
        let live = shared.sound.live_stats();
        let mut total = self.totals;
        live.iter().for_each(|more| audio::add(&mut total, more));
        if !self.is_failed && self.rejects.note(now, total.rejected) {
            self.is_failed = true;
            let line = "the decoder refused ten sound frames in a second: the sound stopped";
            shared.log.notice(LogCategory::Audio, line.to_owned());
            self.feed(shared);
        }
        let packets = self.ended.0 + endpoint.map_or(0, |stats| stats.audio_packets_received);
        let bytes = self.ended.1 + endpoint.map_or(0, |stats| stats.audio_bytes_received);
        // The first interval starts at the first sample, so that the first report has a rate.
        if self.mark.is_none() {
            self.mark = Some((now, bytes));
        }
        if is_reported {
            self.bitrate_bps = self.mark.and_then(|(at, before)| {
                let seconds = now.saturating_sub(at).as_secs_f64();
                let bits = bytes.saturating_sub(before) as f64 * 8.0;
                (seconds > 0.0).then_some((bits / seconds) as u64)
            });
            self.mark = Some((now, bytes));
        }
        let heard = shared.sound.heard();
        // The buffer that plays: the newest one that has been rendered.
        let playing = live.iter().rev().find(|stats| stats.target_delay_us != 0);
        let is_started = self.output == AudioOutputState::Started;
        let playout = playing
            .filter(|_| is_started)
            .and_then(|stats| capture_to_playout(stats.output_minus_capture_us?, endpoint?));
        stats.audio_packets_received = Some(packets);
        stats.audio_packets_lost = Some(total.lost);
        stats.audio_packets_recovered = Some(total.recovered);
        stats.audio_packets_late = Some(total.late);
        stats.audio_concealed_ms = Some(total.concealed_ms);
        stats.audio_underruns = Some(total.underruns);
        stats.audio_slips = Some(total.slips);
        stats.audio_target_delay_us = playing.map(|stats| stats.target_delay_us);
        stats.audio_current_delay_us = playing.map(|stats| stats.current_delay_us);
        stats.audio_capture_to_playout_us = playout.map(|(delay, _)| delay);
        stats.audio_capture_to_playout_clock_error_us = playout.map(|(_, error)| error);
        stats.audio_video_offset_us = playout
            .zip(stats.picture_delay_us)
            .map(|((sound, _), picture)| offset(sound, picture));
        stats.audio_bitrate_received_bps = self.bitrate_bps;
        stats.audio_point = match self.host {
            HostAudioState::Paused => Some(SoundPoint::Paused),
            _ => heard.point.map(audio::point_of),
        };
        self.note_refused(shared, &heard, now);
        self.tell(shared, clock::now_us());
    }

    /// Frames a full queue refused are lost frames, which the log counts in one line every
    /// 10 s: after a device switch the queue is full for a moment, and that is no fault.
    fn note_refused(&mut self, shared: &Shared, heard: &Heard, now: Duration) {
        if heard.refused == self.refused_told {
            return;
        }
        self.refused_told = heard.refused;
        let line = "sound frames arrived at a full queue and were dropped";
        shared
            .log
            .repeating(LogLevel::Notice, LogCategory::Audio, line, now);
    }

    /// The host admitted the session again after its connection was lost. The lane goes on
    /// with its buffers' serials and its numbers, for what this admission settled: the host
    /// sends until it says otherwise, and a host that no longer settled `audio` leaves the
    /// session without sound, as [`Self::finish`] does.
    pub(super) fn readmitted(&mut self, shared: &Shared, is_settled: bool) {
        self.host = HostAudioState::Sending;
        shared.sound.set_host_sending(true);
        if is_settled {
            self.is_settled = true;
        } else {
            self.finish(shared);
        }
    }

    /// The session ends: nothing more is queued, and its sound is `Unavailable` again, as
    /// before it settled, which the shell is told before the end is said.
    pub(super) fn finish(&mut self, shared: &Shared) {
        self.attempt = None;
        self.feed(shared);
        self.is_settled = false;
        self.tell(shared, clock::now_us());
    }
}

/// Capture to playout and its clock error: the output time less the capture time, which are
/// on the two ends' clocks, plus the clocks' offset (host less viewer). A negative delay
/// within the error is 0, and beyond it no sample, as for the picture's delay. None while
/// the offset is unknown.
fn capture_to_playout(output_minus_capture_us: i64, endpoint: &ViewerStats) -> Option<(u32, u32)> {
    let error = endpoint.clock_error_us;
    if error == u32::MAX {
        return None;
    }
    let delay = output_minus_capture_us.checked_add(endpoint.clock_offset_us)?;
    if delay < 0 {
        return (delay.unsigned_abs() <= u64::from(error)).then_some((0, error));
    }
    Some((u32::try_from(delay).ok()?, error))
}

/// Sound's capture to playout less the picture's capture to present, within `i32`.
fn offset(sound_us: u32, picture_us: u32) -> i32 {
    let offset = i64::from(sound_us) - i64::from(picture_us);
    offset.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

impl Running {
    /// An AUDIO_STATE from the host, beyond the bound of signals a second or not: the newest
    /// is the one that counts. One in a session that did not settle `audio`, or one this
    /// viewer cannot read, breaks the protocol.
    pub(super) fn on_audio_state(
        &mut self,
        message: &[u8],
        now: Duration,
        is_within_bound: bool,
    ) -> Option<SessionState> {
        if !self.audio.is_settled {
            let line = "the host sent a sound state in a session without sound";
            self.shared.log.error(LogCategory::Audio, line.to_owned());
            return Some(BROKEN);
        }
        let Ok(state) = decode_state(message) else {
            let line = "the host sent a sound state this viewer cannot read";
            self.shared.log.error(LogCategory::Audio, line.to_owned());
            return Some(BROKEN);
        };
        if !is_within_bound {
            let line = "sound states arrived faster than they are read";
            self.shared
                .log
                .repeating(LogLevel::Notice, LogCategory::Audio, line, now);
        }
        self.audio.host = state;
        let is_sending = state == HostAudioState::Sending;
        self.shared.sound.set_host_sending(is_sending);
        self.audio.tell(&self.shared, clock::now_us());
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The offset is added before the bound is judged, and a negative delay is 0 only within
    /// the clock's error; an unknown offset gives no sample.
    #[test]
    fn capture_to_playout_adds_the_offset_and_clamps_only_within_the_error() {
        let endpoint = |offset, error| ViewerStats {
            clock_offset_us: offset,
            clock_error_us: error,
            ..ViewerStats::default()
        };
        assert_eq!(
            capture_to_playout(40_000, &endpoint(-5_000, 300)),
            Some((35_000, 300))
        );
        assert_eq!(
            capture_to_playout(1_000, &endpoint(-1_200, 300)),
            Some((0, 300))
        );
        assert_eq!(capture_to_playout(1_000, &endpoint(-2_000, 300)), None);
        assert_eq!(capture_to_playout(40_000, &endpoint(0, u32::MAX)), None);
    }
}
