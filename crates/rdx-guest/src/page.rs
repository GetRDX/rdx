//! It opens no socket.

use std::collections::VecDeque;

use crate::datagram::{
    stream::{ANSWER_LEN, CARRIER_WEBRTC_DC},
    Answer, Fallback, FromHost, FromPage, InputPressure, PageAttempt, PageOutput, Path, Refusal,
    Silence, Silent, CARRIER_DIRECT_UDP, CARRIER_WEBTRANSPORT, MAX_DATAGRAM,
};
use crate::{
    accept, choose_codec, encode, guest::Dial, Codec, FrameReader, FrameStep, GuestAnswer,
    GuestLink, GuestRequest, HandshakeError, Media, MicAudio, ReceiveProgress, Receiving, Sound,
    Video, GUEST_REFUSAL, HOST_CAP_CODECS, HOST_CAP_DATAGRAM_INPUT, HOST_CAP_DATAGRAM_MIC,
    HOST_CAP_DATAGRAM_NACK, HOST_CAP_DIRECT_P2P, HOST_CAP_WEBRTC_P2P, KNOWN_CODECS,
    OFFERS_RECEIVE_PROGRESS,
};

#[derive(Debug)]
pub enum PageError {
    Link,
    Handshake(HandshakeError),
}

impl std::fmt::Display for PageError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Link => out.write_str(GUEST_REFUSAL),
            Self::Handshake(err) => write!(out, "{err}"),
        }
    }
}

impl std::error::Error for PageError {}

#[derive(Debug)]
pub enum PageStep {
    Send(Vec<u8>),
    Answer(GuestAnswer),
    Media(Media),
    Receiving(Receiving),
    Pending,
    /// The host's ANSWER, SWITCH or OVER for the page's datagram attempt (§3).
    Datagram(LaneStep),
}

/// What a host's lane message did to the page's attempt (§3, §9.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneStep {
    /// The HELLO was accepted and the attempt's keys are made: Probing.
    Answered,
    /// The HELLO was refused; the attempt has ended.
    Refused(Refusal),
    /// The HELLO was accepted, but the exchange gave an all-zero secret: this sealed SILENT `keys` goes on the
    /// stream now, and the page waits for the host's OVER.
    KeysFailed(Vec<u8>),
    /// Video goes on datagrams from `from`. The frames held are delivered from the next
    /// [`PageSession::datagram_timer`] or [`PageSession::datagram`] on, which the page calls at once.
    Switched { from: u32 },
    /// The attempt ended: a SWITCH back to the stream from frame `from`, or an OVER (`from` None). Its keys are
    /// gone, and no datagram is read from here.
    Ended { reason: Fallback, from: Option<u32> },
}

/// Page-side datagram reassembly and recovery counters for live browser diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DatagramStats {
    pub frames_complete: u32,
    pub frames_recovered: u32,
    pub loss_events: u32,
    pub recovers_sent: u32,
    pub shards_received: u32,
    pub shards_expected: u32,
    pub jitter_us: u64,
    pub reorder_grace_us: u64,
    pub srtt_us: u64,
    pub datagram_size: u16,
}

/// What one datagram, timer, or input call gave the page: datagrams for the carrier, video frames to decode
/// (each checked by the reader as a stream frame is), sound packets for playout, ordered Noise stream fallback
/// messages for input (sealed strictly BEFORE `stream` so Noise nonces match transmit order), a sealed SILENT
/// for the stream when the attempt failed, and when to call [`PageSession::datagram_timer`] next (the page's
/// clock in µs).
#[derive(Debug, Default)]
pub struct LaneOutput {
    pub datagrams: Vec<Vec<u8>>,
    pub frames: Vec<Video>,
    pub sounds: Vec<Sound>,
    pub stream_inputs: Vec<Vec<u8>>,
    pub stream: Option<Vec<u8>>,
    pub wake_at: Option<u64>,
}

enum Phase {
    Hello(Box<Dial>),
    Answer(Box<crate::Channel>),
    Media(Box<crate::Channel>),
    Closed,
}

pub struct PageSession {
    phase: Phase,
    request: GuestRequest,
    host_caps: u16,
    pre_negotiated: Option<Codec>,
    frames: FrameReader,
    feedback: Feedback,
    receipt: Option<ReceiveProgress>,
    datagram: Option<PageAttempt>,
    /// Authenticated end-to-end smoothed RTT in µs, persisted across attempts.
    datagram_srtt_us: Option<u64>,
    /// Single-leg carrier RTT in µs (WebTransport/QUIC stats), kept strictly separate from E2E SRTT.
    datagram_carrier_rtt_us: Option<u64>,
    /// The SWITCH to datagrams read, whose frames the next call with the page's clock starts.
    switch_pending: Option<u32>,
    /// Unsealed reliable input actions orphaned by an input-lane stall or attempt teardown,
    /// drained into the ordered Noise stream via `take_input_fallback` or `LaneOutput::stream_inputs`.
    pending_input_fallback: VecDeque<Media>,
}

/// Bound on buffered unsealed fallback input actions waiting to be drained onto the ordered
/// stream (well above `INPUT_OUTSTANDING + INPUT_WAITING = 80`, preventing unbounded growth).
const MAX_PENDING_INPUT_FALLBACK: usize = 256;

enum Feedback {
    Disabled,
    EnablePending,
    Enabled,
}

impl PageSession {
    pub fn start(
        id: &[u8],
        fragment: &[u8],
        request: GuestRequest,
    ) -> Result<(Self, Vec<u8>), PageError> {
        let link = GuestLink::parse(id, fragment).map_err(|_| PageError::Link)?;
        let (dial, hello) = Dial::start(&link).map_err(PageError::Handshake)?;
        Ok((
            Self {
                phase: Phase::Hello(Box::new(dial)),
                request,
                host_caps: 0,
                pre_negotiated: None,
                frames: FrameReader::default(),
                feedback: Feedback::Disabled,
                receipt: None,
                datagram: None,
                datagram_srtt_us: None,
                datagram_carrier_rtt_us: None,
                switch_pending: None,
                pending_input_fallback: VecDeque::new(),
            },
            hello,
        ))
    }

    /// A Web Connect page's session (`docs/web-connect.md`): message 1 under the keys its grant
    /// names. The page sends the grant to the relay before it, and reads the rest as a guest
    /// link's page does.
    pub fn start_web(
        keys: crate::WebKeys<'_>,
        request: GuestRequest,
    ) -> Result<(Self, Vec<u8>), PageError> {
        Self::start_web_with(keys, request, &[])
    }

    /// As [`PageSession::start_web`], with the first message of a connection password's
    /// exchange inside message 1. [`PageSession::web_psk`] then takes the exchange's key
    /// before the host's message 2 is read.
    pub fn start_web_with(
        keys: crate::WebKeys<'_>,
        request: GuestRequest,
        password_request: &[u8],
    ) -> Result<(Self, Vec<u8>), PageError> {
        let (dial, hello) =
            Dial::start_web_with(keys, password_request).map_err(PageError::Handshake)?;
        Ok((
            Self {
                phase: Phase::Hello(Box::new(dial)),
                request,
                host_caps: 0,
                pre_negotiated: None,
                frames: FrameReader::default(),
                feedback: Feedback::Disabled,
                receipt: None,
                datagram: None,
                datagram_srtt_us: None,
                datagram_carrier_rtt_us: None,
                switch_pending: None,
                pending_input_fallback: VecDeque::new(),
            },
            hello,
        ))
    }

    /// The key of a finished password exchange. Only before message 2.
    pub fn web_psk(&mut self, psk: &[u8; 32]) -> Result<(), HandshakeError> {
        match &mut self.phase {
            Phase::Hello(dial) => dial.web_psk(psk),
            _ => Err(HandshakeError::Failed),
        }
    }

    /// The capability mask advertised in the host's [`HostHello`](crate::HostHello), or `0`
    /// before message 2 or from an older host.
    pub fn host_capabilities(&self) -> u16 {
        self.host_caps
    }

    /// Whether the host advertised [`HOST_CAP_DIRECT_P2P`] in its `HostHello`.
    pub fn host_supports_direct_p2p(&self) -> bool {
        self.host_caps & HOST_CAP_DIRECT_P2P != 0
    }

    /// Whether the host advertised [`HOST_CAP_WEBRTC_P2P`] in its `HostHello`.
    pub fn host_supports_webrtc_p2p(&self) -> bool {
        self.host_caps & HOST_CAP_WEBRTC_P2P != 0
    }

    /// Whether the host advertised [`HOST_CAP_CODECS`] in its `HostHello`.
    pub fn host_supports_codecs(&self) -> bool {
        self.host_caps & HOST_CAP_CODECS != 0
    }

    /// Whether the host advertised [`HOST_CAP_DATAGRAM_INPUT`] in its `HostHello`.
    pub fn host_supports_datagram_input(&self) -> bool {
        self.host_caps & HOST_CAP_DATAGRAM_INPUT != 0
    }

    /// Whether the host advertised [`HOST_CAP_DATAGRAM_NACK`] in its `HostHello`.
    pub fn host_supports_datagram_nack(&self) -> bool {
        self.host_caps & HOST_CAP_DATAGRAM_NACK != 0
    }

    /// Whether the host advertised [`HOST_CAP_DATAGRAM_MIC`] in its `HostHello`.
    pub fn host_supports_datagram_mic(&self) -> bool {
        self.host_caps & HOST_CAP_DATAGRAM_MIC != 0
    }

    /// Whether this session can currently send `MIC_AUDIO` (`0x31`) on the datagram lane.
    pub fn can_send_datagram_mic(&self) -> bool {
        self.host_supports_datagram_mic()
            && self
                .datagram
                .as_ref()
                .is_some_and(PageAttempt::can_send_mic)
    }

    /// Seals one `MIC_AUDIO` (`0x31`) datagram when the datagram lane is active and
    /// [`HOST_CAP_DATAGRAM_MIC`] was negotiated; returns `Ok(None)` when the caller should fall
    /// back to sealing `Media::MicAudio` on the Noise stream.
    pub fn send_mic_datagram(&mut self, mic: &MicAudio) -> Result<Option<Vec<u8>>, HandshakeError> {
        if !matches!(self.phase, Phase::Media(_)) {
            return Err(HandshakeError::Failed);
        }
        if !self.host_supports_datagram_mic() {
            crate::encode_mic_audio(mic)?;
            return Ok(None);
        }
        match self.datagram.as_mut() {
            Some(page) => page.send_mic_audio(mic),
            None => {
                crate::encode_mic_audio(mic)?;
                Ok(None)
            }
        }
    }

    /// Whether this session can currently send guest input actions on the datagram lane.
    pub fn can_send_datagram_input(&self) -> bool {
        self.host_supports_datagram_input()
            && self.pending_input_fallback.is_empty()
            && self
                .datagram
                .as_ref()
                .is_some_and(PageAttempt::can_send_input)
    }

    /// Whether any orphaned reliable input actions are waiting to be drained on the ordered stream.
    pub fn has_input_fallback(&self) -> bool {
        !self.pending_input_fallback.is_empty()
    }

    /// Pops and seals the next orphaned reliable input action for the ordered Noise stream.
    /// Call after `datagram_silent(...)` or `LaneStep::Ended` to preserve Noise nonce ordering.
    pub fn take_input_fallback(&mut self) -> Result<Option<Vec<u8>>, HandshakeError> {
        let Some(media) = self.pending_input_fallback.pop_front() else {
            return Ok(None);
        };
        match self.seal(&media) {
            Ok(sealed) => Ok(Some(sealed)),
            Err(err) => {
                // Only re-queue when the session is not in Media phase; never permanently poison
                // the queue head with an un-sealable item.
                if !matches!(self.phase, Phase::Media(_)) {
                    self.pending_input_fallback.push_front(media);
                }
                Err(err)
            }
        }
    }

    fn push_input_fallback(&mut self, items: impl IntoIterator<Item = Media>) {
        for media in items {
            if self.pending_input_fallback.len() >= MAX_PENDING_INPUT_FALLBACK {
                self.pending_input_fallback.pop_front();
            }
            self.pending_input_fallback.push_back(media);
        }
    }

    /// The video codec pre-negotiated from message 3's codec mask once the host's `Offer` arrives,
    /// or `None` if an older host, no codec mask was sent, or no common video codec exists.
    pub fn pre_negotiated_codec(&self) -> Option<Codec> {
        self.pre_negotiated
    }

    /// The Noise handshake hash once message 2 has opened, for deriving Direct P2P punch keys.
    pub fn binding(&self) -> Option<[u8; 32]> {
        match &self.phase {
            Phase::Answer(channel) | Phase::Media(channel) => Some(channel.binding()),
            Phase::Hello(_) | Phase::Closed => None,
        }
    }

    pub fn take(&mut self, bytes: &[u8]) -> Result<PageStep, HandshakeError> {
        match std::mem::replace(&mut self.phase, Phase::Closed) {
            Phase::Hello(dial) => {
                let (channel, hello, proof) = dial.finish(bytes, self.request)?;
                self.host_caps = hello.capabilities();
                self.phase = Phase::Answer(Box::new(channel));
                Ok(PageStep::Send(proof))
            }
            Phase::Answer(mut channel) => {
                let plain = channel.open(bytes)?;
                let answer = GuestAnswer::read(&plain)?;
                self.phase = Phase::Media(channel);
                Ok(PageStep::Answer(answer))
            }
            Phase::Media(mut channel) => {
                let plain = channel.open(bytes)?;
                let step = accept(&mut self.frames, &plain)?;
                self.phase = Phase::Media(channel);
                match step {
                    FrameStep::Media(media) => {
                        match &media {
                            Media::Offer(bits) => {
                                if bits & OFFERS_RECEIVE_PROGRESS != 0 {
                                    self.feedback = Feedback::EnablePending;
                                }
                                if self.host_supports_codecs() && self.request.codecs != 0 {
                                    let picked =
                                        choose_codec(*bits, self.request.codecs & KNOWN_CODECS);
                                    if picked.video().is_some() {
                                        self.pre_negotiated = Some(picked);
                                        self.frames.said(&Media::Choose(picked));
                                    }
                                }
                            }
                            Media::Jpeg(jpeg) => self.received(jpeg.frame, jpeg.bytes.len() as u32),
                            Media::Video(video) => {
                                self.received(Some(video.frame), video.bytes.len() as u32)
                            }
                            _ => {}
                        }
                        Ok(PageStep::Media(media))
                    }
                    FrameStep::Receiving(progress) => {
                        self.received(progress.frame(), progress.received_bytes());
                        Ok(PageStep::Receiving(progress))
                    }
                    FrameStep::Pending => Ok(PageStep::Pending),
                    FrameStep::Datagram(message) => self.lane(message),
                }
            }
            Phase::Closed => Err(HandshakeError::Failed),
        }
    }

    /// Seals what the page sends, and tells the page's reader of it ([`FrameReader::said`]), so
    /// that what the host sends after a choice or a listen is read by what the page asked for.
    /// Refuses P2P tags (26/27/28) unless the host negotiated the matching P2P capability.
    pub fn seal(&mut self, media: &Media) -> Result<Vec<u8>, HandshakeError> {
        let disallowed = match media {
            Media::P2pConsent(_) => {
                !self.host_supports_direct_p2p() && !self.host_supports_webrtc_p2p()
            }
            Media::P2pCandidates(_) => !self.host_supports_direct_p2p(),
            Media::P2pRtcSignal(_) => !self.host_supports_webrtc_p2p(),
            _ => false,
        };
        if disallowed {
            return Err(HandshakeError::Failed);
        }
        let Phase::Media(channel) = &mut self.phase else {
            return Err(HandshakeError::Failed);
        };
        let sealed = channel.seal(&encode(media)?)?;
        self.frames.said(media);
        if let Media::Shown(frame) = media {
            if self.receipt.is_some_and(|receipt| receipt.frame <= *frame) {
                self.receipt = None;
            }
        }
        Ok(sealed)
    }

    fn received(&mut self, frame: Option<u32>, received: u32) {
        if !matches!(self.feedback, Feedback::Disabled) {
            self.receipt = frame.map(|frame| ReceiveProgress { frame, received });
        }
    }

    pub fn feedback_pending(&self) -> bool {
        matches!(self.phase, Phase::Media(_))
            && (matches!(self.feedback, Feedback::EnablePending) || self.receipt.is_some())
    }

    /// Called by the single writer only when it can send the returned Noise message.
    /// Progress coalesces before sealing, so replacing a receipt never skips a nonce.
    pub fn take_feedback(&mut self) -> Result<Option<Vec<u8>>, HandshakeError> {
        let media = match self.feedback {
            Feedback::Disabled => return Ok(None),
            Feedback::EnablePending => Media::ReceiveProgressEnabled,
            Feedback::Enabled => match self.receipt {
                Some(receipt) => Media::ReceiveProgress(receipt),
                None => return Ok(None),
            },
        };
        let sealed = self.seal(&media)?;
        match media {
            Media::ReceiveProgressEnabled => self.feedback = Feedback::Enabled,
            Media::ReceiveProgress(_) => self.receipt = None,
            _ => unreachable!(),
        }
        Ok(Some(sealed))
    }

    fn seal_lane(&mut self, message: FromPage) -> Result<Vec<u8>, HandshakeError> {
        let Phase::Media(channel) = &mut self.phase else {
            return Err(HandshakeError::Failed);
        };
        channel.seal(&message.encode()?)
    }

    /// The sealed DATAGRAM_HELLO of `attempt` (the page's count, §3.1) for a carrier whose largest datagram is
    /// `carrier_max` under the relay's `max`. The attempt's X25519 private key stays in this session. Refused
    /// before the host's offer and a choice of a video codec, while an attempt is outstanding or open, and for a
    /// size under 1024.
    pub fn datagram_hello(
        &mut self,
        attempt: u8,
        carrier_max: u32,
        relay_max: u32,
    ) -> Result<Vec<u8>, HandshakeError> {
        self.datagram_hello_with_carrier(attempt, CARRIER_WEBTRANSPORT, carrier_max, relay_max)
    }

    /// The sealed DATAGRAM_HELLO of `attempt` for a bilateral Direct UDP P2P carrier
    /// (`CARRIER_DIRECT_UDP`), refused unless the host negotiated [`HOST_CAP_DIRECT_P2P`].
    pub fn datagram_hello_direct(
        &mut self,
        attempt: u8,
        max: u16,
    ) -> Result<Vec<u8>, HandshakeError> {
        if !self.host_supports_direct_p2p() {
            return Err(HandshakeError::Failed);
        }
        self.datagram_hello_with_carrier(
            attempt,
            CARRIER_DIRECT_UDP,
            u32::from(max),
            u32::from(MAX_DATAGRAM),
        )
    }

    /// The sealed DATAGRAM_HELLO of `attempt` for a bilateral WebRTC DataChannel P2P carrier
    /// (`CARRIER_WEBRTC_DC`), refused unless the host negotiated [`HOST_CAP_WEBRTC_P2P`].
    pub fn datagram_hello_webrtc(
        &mut self,
        attempt: u8,
        max: u16,
    ) -> Result<Vec<u8>, HandshakeError> {
        if !self.host_supports_webrtc_p2p() {
            return Err(HandshakeError::Failed);
        }
        self.datagram_hello_with_carrier(
            attempt,
            CARRIER_WEBRTC_DC,
            u32::from(max),
            u32::from(MAX_DATAGRAM),
        )
    }

    fn datagram_hello_with_carrier(
        &mut self,
        attempt: u8,
        carrier: u8,
        carrier_max: u32,
        relay_max: u32,
    ) -> Result<Vec<u8>, HandshakeError> {
        if !matches!(self.phase, Phase::Media(_)) || !self.frames.may_hello() {
            return Err(HandshakeError::Failed);
        }
        let (mut page, hello) =
            PageAttempt::start_with_carrier(attempt, carrier, carrier_max, relay_max)?;
        page.set_capabilities(
            self.host_supports_datagram_input(),
            self.host_supports_datagram_nack(),
            self.host_supports_datagram_mic(),
        );
        if let Some(carrier_rtt_us) = self.datagram_carrier_rtt_us {
            page.set_carrier_rtt_us(carrier_rtt_us);
        }
        if let Some(srtt_us) = self.datagram_srtt_us {
            page.set_srtt_us(srtt_us);
        }
        let Phase::Media(channel) = &mut self.phase else {
            return Err(HandshakeError::Failed);
        };
        let sealed = channel.seal(&hello)?;
        self.frames.said_hello(attempt, page.size());
        self.datagram = Some(page);
        self.switch_pending = None;
        Ok(sealed)
    }

    /// Feeds an authenticated end-to-end smoothed RTT in µs (from handshake timing, host
    /// `PaceStats`, or E2E stream/P2P RTT) into the datagram lane's adaptive reorder grace and
    /// recovery horizon. Persists across datagram attempts on this session; `0` is ignored.
    pub fn set_datagram_srtt_us(&mut self, srtt_us: u64) {
        if srtt_us == 0 {
            return;
        }
        self.datagram_srtt_us = Some(srtt_us);
        if let Some(page) = self.datagram.as_mut() {
            page.set_srtt_us(srtt_us);
        }
    }

    /// Feeds a single-leg carrier RTT in µs (e.g. WebTransport/QUIC `getStats().smoothedRtt`).
    /// Kept strictly separate from authenticated E2E `srtt_us`: used only for diagnostics and as
    /// a pre-probe lower bound before any E2E RTT exists; NEVER overwrites an established E2E
    /// `srtt_us`. Persists across attempts; `0` is ignored.
    pub fn set_datagram_carrier_rtt_us(&mut self, rtt_us: u64) {
        if rtt_us == 0 {
            return;
        }
        self.datagram_carrier_rtt_us = Some(rtt_us);
        if let Some(page) = self.datagram.as_mut() {
            page.set_carrier_rtt_us(rtt_us);
        }
    }

    /// Most recently recorded single-leg carrier RTT in µs, if any (separate from E2E `srtt_us`).
    pub fn datagram_carrier_rtt_us(&self) -> Option<u64> {
        self.datagram
            .as_ref()
            .and_then(PageAttempt::carrier_rtt_us)
            .or(self.datagram_carrier_rtt_us)
    }

    /// Snapshot of datagram input lane window pressure (`reliable_in_flight`, `reliable_waiting`,
    /// `srtt_us`, `outstanding_cap`) for adaptive input pacing.
    pub fn datagram_input_pressure(&self) -> InputPressure {
        match self.datagram.as_ref() {
            Some(page) => page.input_pressure(),
            None => InputPressure::idle(
                self.datagram_srtt_us
                    .or(self.datagram_carrier_rtt_us)
                    .unwrap_or(0),
            ),
        }
    }

    /// The sealed DATAGRAM_SILENT for `reason` (§3.5): only for the accepted attempt not yet ended, once.
    pub fn datagram_silent(&mut self, reason: Silence) -> Result<Vec<u8>, HandshakeError> {
        let open = self.frames.open_attempt();
        let attempt = self
            .datagram
            .as_ref()
            .filter(|page| page.may_go_silent() && open == Some(page.attempt()))
            .map(PageAttempt::attempt)
            .ok_or(HandshakeError::Failed)?;
        let sealed = self.seal_lane(FromPage::Silent(Silent { attempt, reason }))?;
        if let Some(page) = self.datagram.as_mut() {
            let orphaned = page.drain_unacked_input();
            page.go_silent(reason);
            self.push_input_fallback(orphaned);
        }
        Ok(sealed)
    }

    /// Same as [`Self::datagram_silent`], additionally draining and sealing any orphaned reliable
    /// input actions strictly BEFORE sealing `SILENT` so Noise nonces match transmit order.
    pub fn datagram_silent_with_fallback(
        &mut self,
        reason: Silence,
    ) -> Result<(Vec<Vec<u8>>, Vec<u8>), HandshakeError> {
        if !matches!(self.phase, Phase::Media(_)) {
            return Err(HandshakeError::Failed);
        }
        let open = self.frames.open_attempt();
        let attempt = self
            .datagram
            .as_ref()
            .filter(|page| page.may_go_silent() && open == Some(page.attempt()))
            .map(PageAttempt::attempt)
            .ok_or(HandshakeError::Failed)?;
        if let Some(page) = self.datagram.as_mut() {
            let orphaned = page.drain_unacked_input();
            self.push_input_fallback(orphaned);
        }
        let stream_inputs = self.drain_sealed_input_fallback();
        let silent = self.seal_lane(FromPage::Silent(Silent { attempt, reason }))?;
        if let Some(page) = self.datagram.as_mut() {
            page.go_silent(reason);
        }
        Ok((stream_inputs, silent))
    }

    /// Drops the attempt and its keys, as the page's end does (§9.4): no datagram is read from here, and the
    /// stream's messages for the attempt are still read. While its HELLO is unanswered the page cannot send
    /// [`Self::datagram_silent`], so this gives the SILENT `carrier` for the stream: the host ends an attempt it
    /// accepted with OVER, ignores it after a refusal, and the ANSWER to the HELLO, either way, ends no session.
    /// Otherwise None: the page sends its SILENT first.
    pub fn datagram_end(&mut self) -> Option<Vec<u8>> {
        let unanswered = self
            .datagram
            .as_ref()
            .map(PageAttempt::attempt)
            .filter(|attempt| self.frames.unanswered_hello() == Some(*attempt));
        self.drop_attempt();
        let attempt = unanswered?;
        self.seal_lane(FromPage::Silent(Silent {
            attempt,
            reason: Silence::Carrier,
        }))
        .ok()
    }

    /// Same as [`Self::datagram_end`], additionally sealing any orphaned reliable input actions
    /// strictly BEFORE the optional `SILENT(Carrier)` so Noise nonces match transmit order.
    pub fn datagram_end_with_fallback(&mut self) -> (Vec<Vec<u8>>, Option<Vec<u8>>) {
        let unanswered = self
            .datagram
            .as_ref()
            .map(PageAttempt::attempt)
            .filter(|attempt| self.frames.unanswered_hello() == Some(*attempt));
        self.drop_attempt();
        let stream_inputs = self.drain_sealed_input_fallback();
        let stream = unanswered.and_then(|attempt| {
            self.seal_lane(FromPage::Silent(Silent {
                attempt,
                reason: Silence::Carrier,
            }))
            .ok()
        });
        (stream_inputs, stream)
    }

    fn drain_sealed_input_fallback(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Ok(Some(sealed)) = self.take_input_fallback() {
            out.push(sealed);
        }
        out
    }

    fn drop_attempt(&mut self) {
        if let Some(mut page) = self.datagram.take() {
            let orphaned = page.drain_unacked_input();
            self.push_input_fallback(orphaned);
        }
        self.switch_pending = None;
    }

    fn lane(&mut self, message: FromHost) -> Result<PageStep, HandshakeError> {
        self.lane_step(message)
            .map(|step| step.map_or(PageStep::Pending, PageStep::Datagram))
    }

    /// None for the ANSWER that accepted an attempt the page already ended with its SILENT `carrier`.
    fn lane_step(&mut self, message: FromHost) -> Result<Option<LaneStep>, HandshakeError> {
        let Phase::Media(channel) = &self.phase else {
            return Err(HandshakeError::Failed);
        };
        let binding = channel.binding();
        match message {
            FromHost::Answer(Answer::Refused { refusal, .. }) => {
                self.datagram = None;
                Ok(Some(LaneStep::Refused(refusal)))
            }
            FromHost::Answer(answer) => {
                let Answer::Accepted {
                    channel,
                    size,
                    public,
                    ..
                } = answer
                else {
                    return Err(HandshakeError::Malformed);
                };
                let bytes: [u8; ANSWER_LEN] = answer
                    .encode()?
                    .try_into()
                    .map_err(|_| HandshakeError::Malformed)?;
                let Some(page) = self.datagram.as_mut() else {
                    return Ok(None);
                };
                match page.answered(&bytes, channel, size, &public, &binding) {
                    Ok(()) => Ok(Some(LaneStep::Answered)),
                    Err(reason) => {
                        let attempt = page.attempt();
                        let silent = FromPage::Silent(Silent { attempt, reason });
                        self.seal_lane(silent)
                            .map(|bytes| Some(LaneStep::KeysFailed(bytes)))
                    }
                }
            }
            FromHost::Switch(switch) => match switch.to {
                Path::Datagrams => {
                    self.switch_pending = Some(switch.from);
                    Ok(Some(LaneStep::Switched { from: switch.from }))
                }
                Path::Stream(reason) => {
                    self.drop_attempt();
                    Ok(Some(LaneStep::Ended {
                        reason,
                        from: Some(switch.from),
                    }))
                }
            },
            FromHost::Over(over) => {
                self.drop_attempt();
                Ok(Some(LaneStep::Ended {
                    reason: over.reason,
                    from: None,
                }))
            }
        }
    }

    /// One datagram from the carrier at the page's clock `now_us` (§5.3, §6): what to send back at once, the frames
    /// and sound it completed, and a sealed SILENT when it ended the attempt.
    pub fn datagram(&mut self, bytes: &mut [u8], now_us: u64) -> LaneOutput {
        let mut page_output = PageOutput::default();
        self.start_pending(now_us, &mut page_output);
        if let Some(page) = self.datagram.as_mut() {
            page.datagram(bytes, now_us, &mut page_output);
        }
        self.lane_output(page_output)
    }

    /// The attempt's timers at the page's clock `now_us`: a deferred FEEDBACK, RECOVER's copy and resends, expiry
    /// and the page's silence (§5.9, §6.2, §6.4, §9.1).
    pub fn datagram_timer(&mut self, now_us: u64) -> LaneOutput {
        let mut page_output = PageOutput::default();
        self.start_pending(now_us, &mut page_output);
        if let Some(page) = self.datagram.as_mut() {
            page.timer(now_us, &mut page_output);
        }
        self.lane_output(page_output)
    }

    /// The decoder failed on datagram frame `frame` (§6.4): frames are dropped until a key frame above it, and the
    /// page sends RECOVER with reason 3.
    pub fn datagram_decode_failed(&mut self, frame: u32, now_us: u64) -> LaneOutput {
        let mut page_output = PageOutput::default();
        if let Some(page) = self.datagram.as_mut() {
            page.decode_failed(frame, now_us, &mut page_output);
        }
        self.lane_output(page_output)
    }

    /// Sends a guest input action (`Pointer`, `ButtonPointer`, `Motion`, `Wheel`, `Key`) over the
    /// active datagram lane when supported and ready, or silently falls back to sealing it (along
    /// with any orphaned reliable actions) into `LaneOutput::stream_inputs` for the ordered stream.
    pub fn datagram_send_input(
        &mut self,
        media: Media,
        now_us: u64,
    ) -> Result<LaneOutput, HandshakeError> {
        if !matches!(self.phase, Phase::Media(_)) || !crate::datagram::is_input_media(&media) {
            return Err(HandshakeError::Failed);
        }
        encode(&media)?;
        let mut page_output = PageOutput::default();
        self.start_pending(now_us, &mut page_output);
        let fallback = if self.pending_input_fallback.is_empty() {
            match self.datagram.as_mut() {
                Some(page) => page.send_input(media, now_us, &mut page_output).err(),
                None => Some(media),
            }
        } else {
            Some(media)
        };
        if !page_output.input_fallback.is_empty() {
            let orphaned = std::mem::take(&mut page_output.input_fallback);
            self.push_input_fallback(orphaned);
        }
        if let Some(media) = fallback {
            self.push_input_fallback(std::iter::once(media));
        }
        Ok(self.lane_output(page_output))
    }

    fn start_pending(&mut self, now_us: u64, page_output: &mut PageOutput) {
        if let (Some(from), Some(page)) = (self.switch_pending.take(), self.datagram.as_mut()) {
            page.switched(now_us, from, page_output);
        }
    }

    /// Hands the attempt's frames and sound to the reader's checks; a refusal there, or a failure of the attempt,
    /// seals orphaned reliable inputs FIRST and then the one SILENT (§3.5) so Noise nonces stay ordered.
    fn lane_output(&mut self, page_output: PageOutput) -> LaneOutput {
        let mut output = LaneOutput {
            datagrams: page_output.datagrams,
            ..LaneOutput::default()
        };
        if !page_output.input_fallback.is_empty() {
            self.push_input_fallback(page_output.input_fallback);
        }
        let mut silent = page_output.silent;
        for frame in page_output.frames {
            if silent.is_some() {
                break;
            }
            let prefix = frame.prefix;
            match self
                .frames
                .take_datagram_frame(frame.id, prefix.codec, prefix.key)
            {
                Ok(()) => output.frames.push(Video {
                    width: prefix.width,
                    height: prefix.height,
                    frame: frame.id,
                    key: prefix.key,
                    codec: prefix.codec,
                    bytes: frame.access_unit,
                }),
                Err(_) => silent = Some(Silence::Damaged),
            }
        }
        for sound in page_output.sounds {
            if silent.is_some() {
                break;
            }
            match self.frames.take_datagram_sound(&sound) {
                Ok(sound) => output.sounds.push(sound),
                Err(_) => silent = Some(Silence::Damaged),
            }
        }
        if silent.is_some() {
            if let Some(page) = self.datagram.as_mut() {
                let orphaned = page.drain_unacked_input();
                self.push_input_fallback(orphaned);
            }
        }
        if !self.pending_input_fallback.is_empty() {
            output.stream_inputs = self.drain_sealed_input_fallback();
        }
        if let Some(reason) = silent {
            output.stream = self.datagram_silent(reason).ok();
        }
        output.wake_at = self.datagram_wake();
        output
    }

    /// When the page next calls [`Self::datagram_timer`] at the latest, on its clock in µs; None when nothing
    /// waits.
    pub fn datagram_wake(&self) -> Option<u64> {
        if self.switch_pending.is_some() {
            return Some(0);
        }
        self.datagram.as_ref().and_then(PageAttempt::next_wake)
    }

    /// Snapshot of page-side datagram reassembly counters, jitter, reorder grace, SRTT, and MTU.
    pub fn datagram_stats(&self) -> DatagramStats {
        match self.datagram.as_ref() {
            Some(page) => page.stats(),
            None => DatagramStats {
                srtt_us: self.datagram_srtt_us.unwrap_or(0),
                ..DatagramStats::default()
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant, SystemTime};

    use super::*;
    use crate::datagram::{FromPage, Grounds, HostLane};
    use crate::{
        decode_message, encode_offer, host::Hello as HostHandshake, judge, Codec, Control,
        Deadline, GuestMessage, HostHello, LiveLink, Now, P2pConsent, P2pRtcSignal, Psk,
        RtcSignalKind, VideoCodec,
    };

    fn open_pair(caps: u16) -> (PageSession, crate::Channel) {
        let link = GuestLink::mint().expect("random");
        let now = Now {
            mono: Instant::now(),
            wall: SystemTime::now(),
        };
        let live = LiveLink::new(
            Psk::of(&link),
            Control::Input,
            Deadline::new(
                now.mono + Duration::from_secs(60),
                now.wall + Duration::from_secs(60),
            ),
        );
        let judgment = judge(Some(&live), now).expect("admitted");
        let hello = if caps == 0 {
            HostHello {
                instance: "ab".repeat(32).parse().unwrap(),
                session: [7; 32],
            }
        } else {
            HostHello::with_capabilities("ab".repeat(32).parse().unwrap(), [7; 32], caps)
        };
        let (mut page, msg1) = PageSession::start(
            link.id().text().as_bytes(),
            link.fragment().as_str().as_bytes(),
            GuestRequest::new(true),
        )
        .expect("start");
        let (answering, msg2) = HostHandshake::read(&msg1)
            .unwrap()
            .answer(&judgment, &hello)
            .unwrap();
        let PageStep::Send(msg3) = page.take(&msg2).unwrap() else {
            panic!("expected msg3");
        };
        let (mut host, asked) = answering.confirm(&msg3).unwrap();
        let answer = host
            .seal(&GuestAnswer::settle(Control::Input, asked).bytes())
            .unwrap();
        assert!(matches!(page.take(&answer), Ok(PageStep::Answer(_))));
        (page, host)
    }

    /// `HOST_CAP_WEBRTC_P2P` gates Tag 26 (`P2pConsent`), Tag 28 (`P2pRtcSignal`), and
    /// `CARRIER_WEBRTC_DC` (`datagram_hello_webrtc`); hosts without it are refused on `seal` and
    /// `datagram_hello_webrtc`, while hosts with it accept `CARRIER_WEBRTC_DC` in `HostLane::hello`.
    #[test]
    fn webrtc_p2p_capability_gates_signals_and_carrier_hello() {
        let (mut old_page, _) = open_pair(0);
        assert!(!old_page.host_supports_webrtc_p2p());
        assert!(old_page
            .seal(&Media::P2pConsent(P2pConsent {
                allow: true,
                can_probe: false,
            }))
            .is_err());
        assert!(old_page
            .seal(&Media::P2pRtcSignal(P2pRtcSignal {
                attempt_id: 1,
                kind: RtcSignalKind::Offer,
                payload: "v=0".into(),
            }))
            .is_err());
        assert!(old_page.datagram_hello_webrtc(0, MAX_DATAGRAM).is_err());

        let (mut page, mut host) = open_pair(HOST_CAP_WEBRTC_P2P);
        assert!(page.host_supports_webrtc_p2p());
        assert!(!page.host_supports_direct_p2p());

        // Tag 26 and Tag 28 seal cleanly; Tag 27 (Direct UDP candidates) stays gated.
        let consent_wire = page
            .seal(&Media::P2pConsent(P2pConsent {
                allow: true,
                can_probe: false,
            }))
            .expect("consent sealed");
        assert!(matches!(
            decode_message(&host.open(&consent_wire).unwrap()),
            Ok(GuestMessage::Media(Media::P2pConsent(P2pConsent {
                allow: true,
                can_probe: false
            })))
        ));
        let signal = P2pRtcSignal {
            attempt_id: 1,
            kind: RtcSignalKind::Offer,
            payload: "v=0\r\n".into(),
        };
        let sig_wire = page
            .seal(&Media::P2pRtcSignal(signal.clone()))
            .expect("signal sealed");
        assert!(matches!(
            decode_message(&host.open(&sig_wire).unwrap()),
            Ok(GuestMessage::Media(Media::P2pRtcSignal(seen))) if seen == signal
        ));

        // Offer and choose H.264, then open a CARRIER_WEBRTC_DC datagram HELLO into HostLane.
        let offer = host
            .seal(&encode_offer(VideoCodec::H264.bit()).unwrap())
            .unwrap();
        assert!(matches!(
            page.take(&offer),
            Ok(PageStep::Media(Media::Offer(_)))
        ));
        let choose_sealed = page.seal(&Media::Choose(Codec::H264)).unwrap();
        assert!(matches!(
            decode_message(&host.open(&choose_sealed).unwrap()),
            Ok(GuestMessage::Media(Media::Choose(Codec::H264)))
        ));

        let hello_sealed = page
            .datagram_hello_webrtc(0, MAX_DATAGRAM)
            .expect("webrtc hello");
        let GuestMessage::Datagram(FromPage::Hello(hello)) =
            decode_message(&host.open(&hello_sealed).unwrap()).unwrap()
        else {
            panic!("expected datagram hello");
        };
        assert_eq!(hello.carrier, CARRIER_WEBRTC_DC);

        let mut lane = HostLane::default();
        let answered = lane
            .hello(
                hello,
                1_000,
                Grounds {
                    is_off: false,
                    is_early: false,
                    lane_max: Some(MAX_DATAGRAM),
                    is_video: true,
                    binding: host.binding(),
                },
            )
            .expect("host accepts CARRIER_WEBRTC_DC");
        assert!(answered.refusal.is_none());
        let answer_sealed = host.seal(&answered.message).unwrap();
        assert!(matches!(
            page.take(&answer_sealed),
            Ok(PageStep::Datagram(LaneStep::Answered))
        ));
    }
}
