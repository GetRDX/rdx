//! The page's side of one attempt, sans IO (§4, §5, §6, §9.1): its X25519 key until the ANSWER, then its keys, the
//! reassembly, PONGs, FEEDBACK, RECOVER and the page's silence and forgery checks. The page's clock in µs comes in
//! with every call. [`crate::PageSession`] holds it beside the stream's reader, which owns the frame numbers (§12).

use std::collections::VecDeque;

use rdx_datagram::{
    Feedback, Recover, RecoverReason, ShardHeader, FEEDBACK_BODY, OVERHEAD, RECOVER_BODY,
};

use super::input::{InputAck, InputPressure, InputSender};
use super::keys::{Ephemeral, Schedule};
use super::packet::{
    self, shard_size, GuestNack, GuestPing, GuestPong, PageReceives, Received, Receiver, Sender,
    COMPACT_PING_BODY, MAX_BLOB, PONG_CAP_AUDIO_RED, PONG_CAP_COMPACT_PING,
};
use super::reassembly::{Damaged, Delivered, Output, Reassembly, Spread};
use super::stream::{Hello, Silence, ANSWER_LEN, HELLO_LEN, MAX_DATAGRAM, MIN_DATAGRAM};
use crate::{encode_mic_audio, HandshakeError, Media, MicAudio};

const MS: u64 = 1_000;
/// Minimum silence timeout before the page declares the datagram lane quiet (2 s, scaled up by RTT).
pub(crate) const SILENCE: u64 = 2_000 * MS;
/// Maximum RTT-scaled silence timeout (`clamp(8 * srtt, 2 s, 8 s)`).
pub(crate) const SILENCE_MAX: u64 = 8_000 * MS;
pub(crate) const FEEDBACK_MIN_INTERVAL: u64 = 4 * MS;
pub(crate) const RECOVER_SECOND_AFTER: u64 = 2 * MS;
pub(crate) const RECOVER_RESEND: u64 = 150 * MS;
/// PONGs a second, at most (§5.8).
pub(crate) const PONG_LIMIT: usize = 50;
/// Sound stream message header bytes (tag + seq + capture_us + codec + flags + len).
const SOUND_HEADER_LEN: usize = 17;
const SOUND_TAG: u8 = 11;
const SOUND_FLAG_RESET: u8 = 0x01;

/// What one call gave: datagrams to send on the carrier now, video frames in delivery order, sound messages
/// (tag 11's bytes, for the reader's checks), reliable inputs to replay on the ordered stream if the input
/// lane stalled, and the SILENT the page owes the host, once.
#[derive(Debug, Default)]
pub(crate) struct PageOutput {
    pub(crate) datagrams: Vec<Vec<u8>>,
    pub(crate) frames: Vec<Delivered>,
    pub(crate) sounds: Vec<Vec<u8>>,
    pub(crate) input_fallback: Vec<Media>,
    pub(crate) silent: Option<Silence>,
}

struct Recovering {
    message: Recover,
    first_at: u64,
    second_owed: bool,
    next_resend: u64,
}

struct Keyed {
    size: u16,
    send: Sender,
    receive: Receiver<PageReceives>,
    reassembly: Reassembly,
    switched_at: Option<u64>,
    last_opened: Option<u64>,
    pongs: VecDeque<u64>,
    feedback_owed: bool,
    last_feedback_at: Option<u64>,
    presenting: bool,
    last_delivered: u32,
    sample: Spread,
    owd: (u32, i32),
    recovering: Option<Recovering>,
    recovers_sent: u32,
    input: InputSender,
    last_audio_seq: Option<u32>,
    audio_seen_mask: u64,
    last_audio_reset: Option<(u32, u64)>,
}

impl Keyed {
    fn seal_bounded(&mut self, packet_type: u8, body: &[u8], output: &mut PageOutput) {
        let body_max = usize::from(self.size).saturating_sub(OVERHEAD);
        if body.len() > body_max {
            return;
        }
        if let Some(sealed) = self.send.seal(packet_type, body, body.len()) {
            output.datagrams.push(sealed);
        }
    }

    /// Tracks seen audio sequence numbers in a 64-entry sliding bitmap per reset epoch.
    /// Solo packets always return `true` (preserving out-of-order diagnostics); bundled
    /// `[seq-1, seq]` entries return `true` only when unseen or starting a new reset epoch.
    fn take_audio_seq(&mut self, msg: &[u8], is_solo: bool) -> bool {
        let seq = u32::from_be_bytes([msg[1], msg[2], msg[3], msg[4]]);
        let capture_us = u64::from_be_bytes([
            msg[5], msg[6], msg[7], msg[8], msg[9], msg[10], msg[11], msg[12],
        ]);
        let is_reset = msg[14] & SOUND_FLAG_RESET != 0;
        if is_reset {
            if !is_solo && self.last_audio_reset == Some((seq, capture_us)) {
                return false;
            }
            self.last_audio_reset = Some((seq, capture_us));
            self.last_audio_seq = Some(seq);
            self.audio_seen_mask = 1;
            return true;
        }
        let Some(last) = self.last_audio_seq else {
            self.last_audio_seq = Some(seq);
            self.audio_seen_mask = 1;
            return true;
        };
        if is_newer_seq(seq, last) {
            let advance = seq.wrapping_sub(last);
            self.audio_seen_mask = if advance >= 64 {
                1
            } else {
                (self.audio_seen_mask << advance) | 1
            };
            self.last_audio_seq = Some(seq);
            true
        } else {
            let behind = last.wrapping_sub(seq);
            if behind < 64 {
                let bit = 1u64 << behind;
                let unseen = (self.audio_seen_mask & bit) == 0;
                self.audio_seen_mask |= bit;
                is_solo || unseen
            } else {
                is_solo
            }
        }
    }
}

/// One attempt of the page.
pub(crate) struct PageAttempt {
    attempt: u8,
    own: Option<Ephemeral>,
    hello: [u8; HELLO_LEN],
    keyed: Option<Box<Keyed>>,
    /// Authenticated end-to-end smoothed RTT in µs (`GuestPing.srtt_us`, `InputSender`, or E2E seed).
    srtt_us: Option<u64>,
    /// Single-leg carrier RTT in µs (WebTransport/QUIC stats); never overwrites E2E `srtt_us`.
    carrier_rtt_us: Option<u64>,
    supports_input: bool,
    supports_nack: bool,
    supports_mic: bool,
    /// What failed the attempt: it takes nothing more, and owes the SILENT for it.
    failed: Option<Silence>,
    /// The SILENT this attempt sent, at most one (§3.5).
    silent: Option<Silence>,
}

impl PageAttempt {
    #[cfg(test)]
    pub(crate) fn start(
        attempt: u8,
        carrier_max: u32,
        relay_max: u32,
    ) -> Result<(Self, [u8; HELLO_LEN]), HandshakeError> {
        Self::start_with_carrier(
            attempt,
            super::stream::CARRIER_WEBTRANSPORT,
            carrier_max,
            relay_max,
        )
    }

    /// A fresh key and the HELLO of `attempt` for `carrier` (`CARRIER_WEBTRANSPORT` or
    /// `CARRIER_DIRECT_UDP`), whose largest datagram is `carrier_max` under `relay_max`.
    pub(crate) fn start_with_carrier(
        attempt: u8,
        carrier: u8,
        carrier_max: u32,
        relay_max: u32,
    ) -> Result<(Self, [u8; HELLO_LEN]), HandshakeError> {
        let size = carrier_max.min(relay_max).min(u32::from(MAX_DATAGRAM));
        let size = u16::try_from(size).map_err(|_| HandshakeError::Malformed)?;
        if size < MIN_DATAGRAM {
            return Err(HandshakeError::Malformed);
        }
        let own = Ephemeral::generate()?;
        let hello = Hello {
            attempt,
            carrier,
            size,
            public: own.public(),
        }
        .encode()?;
        let page = Self {
            attempt,
            own: Some(own),
            hello,
            keyed: None,
            srtt_us: None,
            carrier_rtt_us: None,
            supports_input: false,
            supports_nack: false,
            supports_mic: false,
            failed: None,
            silent: None,
        };
        Ok((page, hello))
    }

    /// Configures host-advertised datagram extensions for this attempt.
    pub(crate) fn set_capabilities(
        &mut self,
        supports_input: bool,
        supports_nack: bool,
        supports_mic: bool,
    ) {
        self.supports_input = supports_input;
        self.supports_nack = supports_nack;
        self.supports_mic = supports_mic;
        if let Some(keyed) = self.keyed.as_mut() {
            keyed.reassembly.set_nack_enabled(supports_nack);
        }
    }

    /// The largest datagram its HELLO said.
    pub(crate) fn size(&self) -> u16 {
        u16::from_be_bytes([self.hello[4], self.hello[5]])
    }

    pub(crate) fn attempt(&self) -> u8 {
        self.attempt
    }

    /// Feeds an authenticated end-to-end smoothed RTT in µs into reassembly so reorder grace adapts
    /// immediately even before OWD jitter samples warm up. Zero is ignored as unmeasured.
    pub(crate) fn set_srtt_us(&mut self, srtt_us: u64) {
        if srtt_us == 0 {
            return;
        }
        self.srtt_us = Some(srtt_us);
        if let Some(keyed) = self.keyed.as_mut() {
            keyed.reassembly.set_srtt_us(srtt_us);
        }
    }

    /// Feeds a single-leg carrier RTT in µs (e.g. WebTransport/QUIC stats). Used only for
    /// diagnostics and as a pre-probe lower bound before any E2E `srtt_us` exists; NEVER overwrites
    /// an established E2E `srtt_us`. Zero is ignored as unmeasured.
    pub(crate) fn set_carrier_rtt_us(&mut self, rtt_us: u64) {
        if rtt_us == 0 {
            return;
        }
        self.carrier_rtt_us = Some(rtt_us);
        if let Some(keyed) = self.keyed.as_mut() {
            keyed.reassembly.set_carrier_rtt_us(rtt_us);
        }
    }

    pub(crate) fn carrier_rtt_us(&self) -> Option<u64> {
        self.carrier_rtt_us
    }

    fn e2e_srtt_us(&self) -> Option<u64> {
        self.keyed
            .as_ref()
            .and_then(|keyed| keyed.reassembly.srtt_us())
            .or(self.srtt_us)
    }

    fn effective_rtt_us(&self) -> Option<u64> {
        self.e2e_srtt_us().or(self.carrier_rtt_us)
    }

    /// Snapshot of datagram input lane window pressure for adaptive caller pacing.
    pub(crate) fn input_pressure(&self) -> InputPressure {
        let srtt = self.effective_rtt_us();
        match self.keyed.as_deref() {
            Some(keyed) if keyed.switched_at.is_some() => keyed.input.pressure(srtt),
            _ => InputPressure::idle(srtt.unwrap_or(0)),
        }
    }

    /// The accepted ANSWER (§4): the keys, or the SILENT `keys` the page owes for an all-zero result.
    pub(crate) fn answered(
        &mut self,
        answer: &[u8; ANSWER_LEN],
        channel: u32,
        size: u16,
        host_public: &[u8; 32],
        binding: &[u8; 32],
    ) -> Result<(), Silence> {
        let own = self.own.take().ok_or(Silence::Keys)?;
        let Some(shared) = own.agree(host_public) else {
            self.silent = Some(Silence::Keys);
            return Err(Silence::Keys);
        };
        let keys = Schedule::derive(binding, &self.hello, answer, &shared).page();
        let mut reassembly = Reassembly::new(shard_size(size));
        reassembly.set_nack_enabled(self.supports_nack);
        if let Some(carrier_rtt_us) = self.carrier_rtt_us {
            reassembly.set_carrier_rtt_us(carrier_rtt_us);
        }
        if let Some(srtt_us) = self.srtt_us {
            reassembly.set_srtt_us(srtt_us);
        }
        self.keyed = Some(Box::new(Keyed {
            size,
            send: Sender::new(keys.send, channel),
            receive: Receiver::new(keys.receive, channel, size, PageReceives),
            reassembly,
            switched_at: None,
            last_opened: None,
            pongs: VecDeque::new(),
            feedback_owed: false,
            last_feedback_at: None,
            presenting: false,
            last_delivered: 0,
            sample: Spread::default(),
            owd: (0, 0),
            recovering: None,
            recovers_sent: 0,
            input: InputSender::default(),
            last_audio_seq: None,
            audio_seen_mask: 0,
            last_audio_reset: None,
        }));
        Ok(())
    }

    /// Whether SILENT may still go for this attempt: it was accepted and none went.
    pub(crate) fn may_go_silent(&self) -> bool {
        self.keyed.is_some() && self.silent.is_none()
    }

    /// The SILENT for `reason` is going: no second one, and the attempt takes nothing more.
    pub(crate) fn go_silent(&mut self, reason: Silence) {
        self.silent.get_or_insert(reason);
        self.failed.get_or_insert(reason);
    }

    /// The attempt failed for `reason`: it takes nothing more, and the SILENT is owed once.
    fn fail(&mut self, reason: Silence, output: &mut PageOutput) {
        if self.may_go_silent() && self.failed.is_none() {
            self.failed = Some(reason);
            output.silent = Some(reason);
        }
    }

    fn is_done(&self) -> bool {
        self.failed.is_some() || self.silent.is_some()
    }

    fn silence_timeout(&self) -> u64 {
        let srtt = self.effective_rtt_us().unwrap_or(0);
        srtt.saturating_mul(8).clamp(SILENCE, SILENCE_MAX)
    }

    /// Whether this attempt can currently send `MIC_AUDIO` (`0x31`) datagrams.
    pub(crate) fn can_send_mic(&self) -> bool {
        if !self.supports_mic || self.is_done() {
            return false;
        }
        self.keyed
            .as_ref()
            .is_some_and(|keyed| keyed.switched_at.is_some())
    }

    /// Seals one `MIC_AUDIO` (`0x31`) datagram when the lane is active and `HOST_CAP_DATAGRAM_MIC`
    /// was negotiated, returning `Ok(None)` when the caller should fall back to the Noise stream.
    pub(crate) fn send_mic_audio(
        &mut self,
        mic: &MicAudio,
    ) -> Result<Option<Vec<u8>>, HandshakeError> {
        let body = encode_mic_audio(mic)?;
        if !self.can_send_mic() {
            return Ok(None);
        }
        let Some(keyed) = self.keyed.as_mut() else {
            return Ok(None);
        };
        let body_max = usize::from(keyed.size).saturating_sub(OVERHEAD);
        if body.len() > body_max {
            return Ok(None);
        }
        Ok(keyed.send.seal(packet::MIC_AUDIO, &body, body.len()))
    }

    /// Whether this attempt can currently send guest input actions on the datagram lane.
    pub(crate) fn can_send_input(&self) -> bool {
        if !self.supports_input || self.is_done() {
            return false;
        }
        self.keyed
            .as_ref()
            .is_some_and(|keyed| keyed.switched_at.is_some() && keyed.input.is_ready())
    }

    /// Sends one guest input `Media` on the datagram lane, returning `Err(media)` when the lane
    /// is inactive, unsupported, full, or stalled so the caller can fall back to the Noise stream.
    pub(crate) fn send_input(
        &mut self,
        media: Media,
        now: u64,
        output: &mut PageOutput,
    ) -> Result<(), Media> {
        if !self.supports_input || self.is_done() || !super::input::is_input_media(&media) {
            return Err(media);
        }
        let srtt = self.effective_rtt_us();
        let Some(keyed) = self
            .keyed
            .as_mut()
            .filter(|keyed| keyed.switched_at.is_some())
        else {
            return Err(media);
        };
        match keyed.input.send(now, media, srtt) {
            Ok(Some(body)) => {
                keyed.seal_bounded(packet::INPUT, &body, output);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(media) => {
                output.input_fallback.extend(keyed.input.stall_and_drain());
                Err(media)
            }
        }
    }

    /// Drains all unacked reliable input actions from this attempt for Noise stream fallback.
    pub(crate) fn drain_unacked_input(&mut self) -> Vec<Media> {
        self.keyed
            .as_mut()
            .map(|keyed| keyed.input.drain_unacked())
            .unwrap_or_default()
    }

    /// The SWITCH to datagrams from `from` was read (§12.2): frames held are delivered from it on.
    pub(crate) fn switched(&mut self, now: u64, from: u32, output: &mut PageOutput) {
        if self.is_done() {
            return;
        }
        let Some(keyed) = self.keyed.as_mut() else {
            return;
        };
        keyed.switched_at = Some(now);
        let mut decided = Output::default();
        let started = keyed.reassembly.start(now, from, &mut decided);
        if started.is_err() {
            self.fail(Silence::Damaged, output);
            return;
        }
        self.decided(now, decided, output);
        self.flush(now, false, output);
    }

    /// One datagram from the carrier (§5.3).
    pub(crate) fn datagram(&mut self, bytes: &mut [u8], now: u64, output: &mut PageOutput) {
        if self.is_done() {
            return;
        }
        let Some(keyed) = self.keyed.as_mut() else {
            return;
        };
        let (packet_type, body) = match keyed.receive.open(bytes) {
            Received::Opened(header, plain) => (header.packet_type, plain),
            Received::Dropped => return,
            Received::Forged => {
                if keyed.receive.is_forged() {
                    self.fail(Silence::Forged, output);
                }
                return;
            }
        };
        keyed.last_opened = Some(now);
        let taken = match packet_type {
            packet::PING => self.ping(body, now, output),
            packet::VIDEO => self.shard(body, false, now, output),
            packet::VIDEO_RETX => self.shard(body, true, now, output),
            packet::AUDIO => self.audio(body, output),
            packet::INPUT_ACK => self.input_ack(body, now, output),
            _ => Err(Damaged),
        };
        if taken.is_err() {
            self.fail(Silence::Damaged, output);
            return;
        }
        self.flush(now, true, output);
    }

    fn ping(&mut self, body: &[u8], now: u64, output: &mut PageOutput) -> Result<(), Damaged> {
        let keyed = self.keyed.as_mut().ok_or(Damaged)?;
        let ping = GuestPing::decode(body).ok_or(Damaged)?;
        if ping.srtt_us > 0 {
            let srtt = u64::from(ping.srtt_us);
            keyed.reassembly.set_srtt_us(srtt);
            self.srtt_us = Some(srtt);
        }
        keyed
            .reassembly
            .on_ping_owd((now as i64).wrapping_sub(ping.t1));
        keyed
            .reassembly
            .on_host_sent(now, ping.last_sent_frame_id)?;
        let since = now.saturating_sub(1_000 * MS);
        while keyed.pongs.front().is_some_and(|at| *at <= since) {
            keyed.pongs.pop_front();
        }
        if keyed.pongs.len() >= PONG_LIMIT {
            return Ok(());
        }
        let pong = GuestPong {
            t1: ping.t1,
            seq: ping.seq,
            t2: now as i64,
            t3: now as i64,
            caps: PONG_CAP_AUDIO_RED | PONG_CAP_COMPACT_PING,
        };
        // Strict 1:1 anti-amplification (`PONG_len <= PING_len`): compact PING draws a compact
        // 64 B PONG, full-MTU PING draws a full-MTU PONG.
        let body_len = body.len().min(usize::from(keyed.size) - OVERHEAD);
        if body_len < COMPACT_PING_BODY {
            return Err(Damaged);
        }
        let sealed = keyed
            .send
            .seal(packet::PONG, &pong.encode(), body_len)
            .ok_or(Damaged)?;
        keyed.pongs.push_back(now);
        output.datagrams.push(sealed);
        Ok(())
    }

    fn shard(
        &mut self,
        body: &[u8],
        is_retx: bool,
        now: u64,
        output: &mut PageOutput,
    ) -> Result<(), Damaged> {
        let keyed = self.keyed.as_mut().ok_or(Damaged)?;
        let header = ShardHeader::decode(body, shard_size(keyed.size), MAX_BLOB).ok_or(Damaged)?;
        if header.discarded_before != 0 {
            return Err(Damaged);
        }
        let shard = &body[rdx_datagram::SHARD_HEADER_LEN..];
        let mut decided = Output::default();
        keyed
            .reassembly
            .on_shard_with_retx(now, header, shard, is_retx, &mut decided)?;
        self.decided(now, decided, output);
        Ok(())
    }

    /// Decodes a single tag-11 audio message or a bundled `[seq-1, seq]` redundant pair.
    /// Single-message packets are always forwarded (preserving out-of-order diagnostics); in a
    /// bundled pair, `seq-1` is emitted only when it has not yet been seen, recovering single-packet
    /// audio drops in ascending sequence order without duplicates.
    fn audio(&mut self, body: &[u8], output: &mut PageOutput) -> Result<(), Damaged> {
        let keyed = self.keyed.as_mut().ok_or(Damaged)?;
        if body.len() < SOUND_HEADER_LEN {
            return Err(Damaged);
        }
        let first_payload = usize::from(u16::from_be_bytes([body[15], body[16]]));
        let first_len = SOUND_HEADER_LEN + first_payload;
        if first_len == body.len() {
            if body[0] == SOUND_TAG {
                keyed.take_audio_seq(body, true);
            }
            output.sounds.push(body.to_vec());
            return Ok(());
        }
        if first_len > body.len() {
            return Err(Damaged);
        }
        let first = &body[..first_len];
        let rest = &body[first_len..];
        if rest.len() < SOUND_HEADER_LEN || first[0] != SOUND_TAG || rest[0] != SOUND_TAG {
            return Err(Damaged);
        }
        let second_payload = usize::from(u16::from_be_bytes([rest[15], rest[16]]));
        if SOUND_HEADER_LEN + second_payload != rest.len() {
            return Err(Damaged);
        }
        if keyed.take_audio_seq(first, false) {
            output.sounds.push(first.to_vec());
        }
        if keyed.take_audio_seq(rest, false) {
            output.sounds.push(rest.to_vec());
        }
        Ok(())
    }

    fn input_ack(&mut self, body: &[u8], now: u64, output: &mut PageOutput) -> Result<(), Damaged> {
        let srtt = self.effective_rtt_us();
        let keyed = self.keyed.as_mut().ok_or(Damaged)?;
        let ack = InputAck::decode(body).ok_or(Damaged)?;
        let ack_out = keyed.input.on_ack(now, ack, srtt);
        if let Some(input_srtt) = ack_out.fresh_srtt_us {
            keyed.reassembly.set_srtt_us(input_srtt);
            self.srtt_us = Some(input_srtt);
        }
        if !ack_out.fallback.is_empty() {
            output.input_fallback.extend(ack_out.fallback);
        }
        if let Some(next_body) = ack_out.body {
            keyed.seal_bounded(packet::INPUT, &next_body, output);
        }
        Ok(())
    }

    /// A decoder failure while video is on datagrams (§6.4): wait for a key frame above `frame`, RECOVER reason 3.
    pub(crate) fn decode_failed(&mut self, frame: u32, now: u64, output: &mut PageOutput) {
        if self.is_done() {
            return;
        }
        let Some(keyed) = self
            .keyed
            .as_mut()
            .filter(|keyed| keyed.switched_at.is_some())
        else {
            return;
        };
        keyed.reassembly.wait_for_key_after(frame);
        if keyed.recovering.is_none() {
            let message = Recover {
                last_good_frame_id: keyed.last_delivered,
                lost_frame_id: frame,
                reason: RecoverReason::DecodeError,
            };
            Self::recover_now(keyed, message, now, true, output);
        }
        self.flush(now, false, output);
    }

    /// Takes what the reassembly decided: frames, losses, the samples, and RECOVER's rule (§6.4).
    fn decided(&mut self, now: u64, decided: Output, output: &mut PageOutput) {
        let Some(keyed) = self.keyed.as_mut() else {
            return;
        };
        if let Some(sample) = decided.sample {
            keyed.sample = sample;
        }
        if let Some(owd) = decided.owd {
            keyed.owd = owd;
        }
        keyed.feedback_owed |= decided.completed || !decided.losses.is_empty();
        let newest_lost = decided.losses.iter().rfind(|loss| loss.new_event).copied();
        for frame in decided.delivered {
            keyed.last_delivered = frame.id;
            keyed.presenting |= keyed.switched_at.is_some();
            output.frames.push(frame);
        }
        for (frame_id, indices) in decided.nacks {
            if let Some(body) = (GuestNack { frame_id, indices }).encode() {
                keyed.seal_bounded(packet::NACK, &body, output);
            }
        }
        if let Some(loss) = newest_lost {
            let message = Recover {
                last_good_frame_id: keyed.last_delivered,
                lost_frame_id: loss.id,
                reason: if loss.had_shards {
                    RecoverReason::FrameLost
                } else {
                    RecoverReason::FrameGap
                },
            };
            let is_first = keyed.recovering.is_none();
            Self::recover_now(keyed, message, now, is_first, output);
        }
        if !keyed.reassembly.is_waiting_for_key() {
            keyed.recovering = None;
        }
    }

    /// Sends a RECOVER at once; the first of a wait also owes its second copy and starts the resends.
    fn recover_now(
        keyed: &mut Keyed,
        message: Recover,
        now: u64,
        is_first: bool,
        output: &mut PageOutput,
    ) {
        if let Some(sealed) = keyed
            .send
            .seal(packet::RECOVER, &message.encode(), RECOVER_BODY)
        {
            keyed.recovers_sent = keyed.recovers_sent.wrapping_add(1);
            output.datagrams.push(sealed);
        }
        match keyed.recovering.as_mut() {
            Some(recovering) if !is_first => recovering.message = message,
            _ => {
                keyed.recovering = Some(Recovering {
                    message,
                    first_at: now,
                    second_owed: true,
                    next_resend: now + RECOVER_RESEND,
                })
            }
        }
    }

    /// The timers at `now`: expiry, retirement, a deferred FEEDBACK, RECOVER's copy and resends, and the page's
    /// silence (§5.9, §6.2, §6.4, §9.1).
    pub(crate) fn timer(&mut self, now: u64, output: &mut PageOutput) {
        if self.is_done() {
            return;
        }
        let Some(keyed) = self.keyed.as_mut() else {
            return;
        };
        let mut decided = Output::default();
        keyed.reassembly.on_timer(now, &mut decided);
        self.decided(now, decided, output);
        if self.supports_input {
            let srtt = self.effective_rtt_us();
            if let Some(keyed) = self
                .keyed
                .as_mut()
                .filter(|keyed| keyed.switched_at.is_some())
            {
                let input_out = keyed.input.on_timer(now, srtt);
                if let Some(body) = input_out.body {
                    keyed.seal_bounded(packet::INPUT, &body, output);
                }
                if !input_out.fallback.is_empty() {
                    output.input_fallback.extend(input_out.fallback);
                }
            }
        }
        self.flush(now, false, output);
    }

    /// What is owed at `now`: RECOVER's second copy (with this datagram's handler, or 2 ms after the first),
    /// resends, FEEDBACK past its interval, and the silence and forgery checks.
    fn flush(&mut self, now: u64, is_handler: bool, output: &mut PageOutput) {
        let Some(keyed) = self.keyed.as_mut() else {
            return;
        };
        if let Some(recovering) = keyed.recovering.as_mut() {
            let second_due = is_handler || now >= recovering.first_at + RECOVER_SECOND_AFTER;
            let mut copies = usize::from(recovering.second_owed && second_due);
            recovering.second_owed &= !second_due;
            if now >= recovering.next_resend {
                copies += 1;
                recovering.next_resend = now + RECOVER_RESEND;
            }
            let body = recovering.message.encode();
            for _ in 0..copies {
                if let Some(sealed) = keyed.send.seal(packet::RECOVER, &body, RECOVER_BODY) {
                    keyed.recovers_sent = keyed.recovers_sent.wrapping_add(1);
                    output.datagrams.push(sealed);
                }
            }
        }
        let interval_passed = keyed
            .last_feedback_at
            .is_none_or(|at| now >= at + FEEDBACK_MIN_INTERVAL);
        if keyed.switched_at.is_some() && keyed.feedback_owed && interval_passed {
            let body = Self::feedback(keyed).encode();
            if let Some(sealed) = keyed.send.seal(packet::FEEDBACK, &body, FEEDBACK_BODY) {
                output.datagrams.push(sealed);
            }
            keyed.feedback_owed = false;
            keyed.last_feedback_at = Some(now);
        }
        let silence_limit = self.silence_timeout();
        let quiet = self.keyed.as_ref().is_some_and(|keyed| {
            keyed.switched_at.is_some_and(|since| {
                now.saturating_sub(keyed.last_opened.map_or(since, |opened| opened.max(since)))
                    >= silence_limit
            })
        });
        if quiet {
            self.fail(Silence::Quiet, output);
        }
    }

    fn feedback(keyed: &Keyed) -> Feedback {
        let counts = keyed.reassembly.counts;
        Feedback {
            last_complete_frame_id: counts.last_complete_frame_id,
            highest_seen_frame_id: counts.highest_seen_frame_id,
            host_sent_frame_id: keyed.reassembly.host_sent(),
            frames_complete: counts.frames_complete,
            frames_recovered: counts.frames_recovered,
            loss_events: counts.loss_events,
            shards_received: counts.shards_received,
            shards_expected: counts.shards_expected,
            owd_frame_id: keyed.owd.0,
            owd_us: keyed.owd.1,
            sample_frame_id: keyed.sample.id,
            sample_shards: keyed.sample.shards,
            sample_recv_spread_us: keyed.sample.recv_spread_us,
            sample_send_spread_us: keyed.sample.send_spread_us,
            srtt_us: keyed
                .reassembly
                .srtt_us()
                .unwrap_or(0)
                .min(u64::from(u32::MAX)) as u32,
            presenting: keyed.presenting,
        }
    }

    /// When [`Self::timer`] next has something to do, None when nothing waits.
    pub(crate) fn next_wake(&self) -> Option<u64> {
        if self.is_done() {
            return None;
        }
        let keyed = self.keyed.as_ref()?;
        let mut wakes = vec![keyed.reassembly.next_deadline()];
        if let Some(recovering) = &keyed.recovering {
            if recovering.second_owed {
                wakes.push(Some(recovering.first_at + RECOVER_SECOND_AFTER));
            }
            wakes.push(Some(recovering.next_resend));
        }
        if keyed.switched_at.is_some() && keyed.feedback_owed {
            wakes.push(Some(
                keyed
                    .last_feedback_at
                    .map_or(0, |at| at + FEEDBACK_MIN_INTERVAL),
            ));
        }
        if self.supports_input && keyed.switched_at.is_some() {
            wakes.push(keyed.input.next_deadline(self.effective_rtt_us()));
        }
        if let Some(since) = keyed.switched_at {
            let from = keyed.last_opened.map_or(since, |opened| opened.max(since));
            wakes.push(Some(from + self.silence_timeout()));
        }
        wakes.into_iter().flatten().min()
    }

    /// Snapshot of page-side datagram reassembly and recovery counters for live diagnostics.
    pub(crate) fn stats(&self) -> crate::DatagramStats {
        match self.keyed.as_deref() {
            Some(keyed) => {
                let counts = keyed.reassembly.counts;
                crate::DatagramStats {
                    frames_complete: counts.frames_complete,
                    frames_recovered: counts.frames_recovered,
                    loss_events: counts.loss_events,
                    recovers_sent: keyed.recovers_sent,
                    shards_received: counts.shards_received,
                    shards_expected: counts.shards_expected,
                    jitter_us: keyed.reassembly.jitter_us(),
                    reorder_grace_us: keyed.reassembly.reorder_grace(),
                    srtt_us: self.e2e_srtt_us().unwrap_or(0),
                    datagram_size: keyed.size,
                }
            }
            None => crate::DatagramStats {
                srtt_us: self.srtt_us.unwrap_or(0),
                ..crate::DatagramStats::default()
            },
        }
    }
}

fn is_newer_seq(seq: u32, last: u32) -> bool {
    seq != last && seq.wrapping_sub(last) < 0x8000_0000
}
