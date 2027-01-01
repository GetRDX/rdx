//! The tab's datagram lane (`docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md` §13.3): the page
//! dials the carrier and moves its bytes, and everything else (the attempt's keys, the packets, the reassembly and
//! the numbering of §12) lives here, inside the same tab as the stream's reader. Times are the page's clock in µs
//! (`performance.now() * 1000`).
//!
//! The order of use: [`GuestTab::datagram_hello`] once the carrier is open; the host's ANSWER, SWITCH and OVER
//! come back through [`GuestTab::take`] as the `Lane…` step kinds; every datagram goes to
//! [`GuestTab::datagram`], and the page calls [`GuestTab::datagram_timer`] by each [`DatagramStep::wake_at`].

use std::collections::VecDeque;

use rdx_guest::datagram::{Fallback, Refusal, Silence};
use rdx_guest::{
    DatagramStats, InputPressure, Key, LaneOutput, LaneStep, Media, MicAudio, Sound, GUEST_REFUSAL,
    MAX_MIC_AUDIO, MIC_CODEC_OPUS_MONO_10MS, MIC_CODEC_OPUS_MONO_20MS,
};
use rdx_input::{KeyTransition, PhysicalKey};
use wasm_bindgen::prelude::*;

use crate::{GuestTab, Step, StepKind};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = JSON, js_name = parse)]
    fn json_parse(text: &str) -> JsValue;
}

/// The page's clock in whole µs: a negative or unreadable reading is the clock's start.
fn micros(now_us: f64) -> u64 {
    if now_us.is_finite() && now_us > 0.0 {
        now_us as u64
    } else {
        0
    }
}

#[wasm_bindgen]
impl GuestTab {
    /// The sealed HELLO for the stream, starting datagram attempt `attempt` (the page's own count, one more than
    /// the last attempt it sent in this session, kept across reconnects of the carrier, §3.1) on a carrier whose
    /// largest datagram is `carrierMax` bytes under the relay's `relayMax`. The attempt's private key stays in the
    /// tab. Throws before the host's offer and a choice of a video codec, while an attempt is open, for a size under
    /// 1024, and once the tab has refused a frame.
    #[wasm_bindgen(js_name = datagramHello)]
    pub fn datagram_hello(
        &mut self,
        attempt: u8,
        carrier_max: u32,
        relay_max: u32,
    ) -> Result<Vec<u8>, JsValue> {
        if self.refused {
            return Err(JsValue::from_str(GUEST_REFUSAL));
        }
        self.session
            .datagram_hello(attempt, carrier_max, relay_max)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// The sealed HELLO for the stream, starting datagram attempt `attempt` over a bilateral
    /// WebRTC DataChannel (`CARRIER_WEBRTC_DC`). Throws unless the host advertised
    /// `HOST_CAP_WEBRTC_P2P`, a video codec was chosen, no attempt is open, `max >= 1024`, and
    /// the tab has not refused a frame.
    #[wasm_bindgen(js_name = datagramHelloWebRtc)]
    pub fn datagram_hello_webrtc(&mut self, attempt: u8, max: u16) -> Result<Vec<u8>, JsValue> {
        self.hello_webrtc(attempt, max)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// The sealed SILENT for the stream, ending the open attempt for `reason` the page saw itself: 1 quiet, 2 the
    /// carrier failed (§3.5). The tab sends the others on its own, in [`DatagramStep::stream`]. Throws for any other
    /// reason, with no accepted attempt, after a SILENT, and once the tab has refused a frame.
    #[wasm_bindgen(js_name = datagramSilent)]
    pub fn datagram_silent(&mut self, reason: u8) -> Result<Vec<u8>, JsValue> {
        let reason = Silence::from_code(reason)
            .filter(|reason| matches!(reason, Silence::Quiet | Silence::Carrier))
            .filter(|_| !self.refused)
            .ok_or_else(|| JsValue::from_str(GUEST_REFUSAL))?;
        self.session
            .datagram_silent(reason)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// One datagram from the carrier at the page's clock: what to send back on the carrier, the video frames it
    /// completed and the sound it carried, and a SILENT for the stream when it ended the attempt.
    pub fn datagram(&mut self, mut bytes: Vec<u8>, now_us: f64) -> DatagramStep {
        let output = if self.refused {
            LaneOutput::default()
        } else {
            self.session.datagram(&mut bytes, micros(now_us))
        };
        self.lane_step(output)
    }

    /// The attempt's timers at the page's clock: a deferred FEEDBACK, a RECOVER's copy and resends, frames lost to
    /// time, the frames a SWITCH released, and SILENT `quiet` after a second with nothing (§9.1).
    #[wasm_bindgen(js_name = datagramTimer)]
    pub fn datagram_timer(&mut self, now_us: f64) -> DatagramStep {
        let output = if self.refused {
            LaneOutput::default()
        } else {
            self.session.datagram_timer(micros(now_us))
        };
        self.lane_step(output)
    }

    /// The browser's decoder failed on datagram frame `frame` (a step's `frame`): frames are dropped until a key
    /// frame above it, and the host is asked for one (§6.4).
    #[wasm_bindgen(js_name = datagramDecodeFailed)]
    pub fn datagram_decode_failed(&mut self, frame: u32, now_us: f64) -> DatagramStep {
        let output = if self.refused {
            LaneOutput::default()
        } else {
            self.session.datagram_decode_failed(frame, micros(now_us))
        };
        self.lane_step(output)
    }

    /// Drops the attempt and its keys: the carrier is gone or the page is leaving. Video stays wherever the host
    /// sends it. Any orphaned reliable inputs are sealed into `nextStreamInput` strictly BEFORE the optional
    /// `stream` (`SILENT carrier` while HELLO is unanswered) so Noise nonces stay ordered.
    #[wasm_bindgen(js_name = datagramEnd)]
    pub fn datagram_end(&mut self) -> DatagramStep {
        let (stream_inputs, stream) = self.session.datagram_end_with_fallback();
        DatagramStep {
            replies: VecDeque::new(),
            frames: VecDeque::new(),
            sounds: VecDeque::new(),
            stream_inputs: stream_inputs.into(),
            stream,
            wake_at: None,
        }
    }

    /// Whether the host advertised `HOST_CAP_DATAGRAM_INPUT` in its `HostHello`.
    #[wasm_bindgen(js_name = hostSupportsDatagramInput)]
    pub fn host_supports_datagram_input(&self) -> bool {
        !self.refused && self.session.host_supports_datagram_input()
    }

    /// Whether this tab can currently send guest input actions over the active datagram lane.
    #[wasm_bindgen(js_name = canSendDatagramInput)]
    pub fn can_send_datagram_input(&self) -> bool {
        !self.refused && self.session.can_send_datagram_input()
    }

    /// Whether the host advertised `HOST_CAP_DATAGRAM_MIC` in its `HostHello`.
    #[wasm_bindgen(js_name = hostSupportsDatagramMic)]
    pub fn host_supports_datagram_mic(&self) -> bool {
        !self.refused && self.session.host_supports_datagram_mic()
    }

    /// Whether this tab can currently send `MIC_AUDIO` (`0x31`) frames over the active datagram
    /// lane (WebTransport or WebRTC DataChannel) instead of the Noise WebSocket stream.
    #[wasm_bindgen(js_name = canSendDatagramMic)]
    pub fn can_send_datagram_mic(&self) -> bool {
        !self.refused && self.session.can_send_datagram_mic()
    }

    /// Seals one viewer-to-host mono Opus microphone frame, routing to datagram `0x31` when
    /// `canSendDatagramMic()` is true or falling back to Noise WebSocket tag `38` (`MicAudio`).
    ///
    /// `flags`: bit 0 (`0x01`) = `reset`, bit 1 (`0x02`) = `pause`; any other bit is rejected.
    /// `codec`: `3` = 20 ms mono Opus, `4` = 10 ms mono Opus (accepted only if host advertised
    /// `micAccepts10ms`). `opus_bytes`: 1..=400 raw Opus bytes.
    #[wasm_bindgen(js_name = sendMicOpus)]
    pub fn send_mic_opus(
        &mut self,
        seq: u32,
        capture_us: f64,
        codec: u8,
        flags: u8,
        opus_bytes: &[u8],
    ) -> Result<MicPacket, JsValue> {
        self.seal_mic_opus(seq, micros(capture_us), codec, flags, opus_bytes)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// Sends a pointer move or button change over the active datagram lane (coalescing pure moves
    /// and piggybacking button edges reliably), or silently falls back to sealing it into
    /// `DatagramStep::nextStreamInput`.
    #[wasm_bindgen(js_name = datagramPointerButtons)]
    pub fn datagram_pointer_buttons(
        &mut self,
        x: u32,
        y: u32,
        buttons: u8,
        now_us: f64,
    ) -> Result<DatagramStep, JsValue> {
        self.send_datagram_pointer_buttons(x, y, buttons, micros(now_us))
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// Sends a relative pointer-lock motion over the active datagram lane, or silently falls back
    /// to sealing it into `DatagramStep::nextStreamInput`.
    #[wasm_bindgen(js_name = datagramMotion)]
    pub fn datagram_motion(
        &mut self,
        dx: i32,
        dy: i32,
        buttons: u8,
        now_us: f64,
    ) -> Result<DatagramStep, JsValue> {
        self.send_datagram_motion(dx, dy, buttons, micros(now_us))
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// Sends a wheel scroll over the active datagram lane, or silently falls back to sealing it
    /// into `DatagramStep::nextStreamInput`.
    #[wasm_bindgen(js_name = datagramWheel)]
    pub fn datagram_wheel(
        &mut self,
        dx: i32,
        dy: i32,
        now_us: f64,
    ) -> Result<DatagramStep, JsValue> {
        self.send_datagram_wheel(dx, dy, micros(now_us))
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// Sends one keyboard transition over the active datagram lane, or silently falls back to
    /// sealing it into `DatagramStep::nextStreamInput`. Returns `undefined` (`None`) ONLY when
    /// the key event is unmapped or ignored (matching [`GuestTab::key`]).
    #[wasm_bindgen(js_name = datagramKey)]
    pub fn datagram_key(
        &mut self,
        code: &str,
        down: bool,
        repeat: bool,
        now_us: f64,
    ) -> Result<Option<DatagramStep>, JsValue> {
        self.send_datagram_key(code, down, repeat, micros(now_us))
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// Releases one held key (ordinary keys first) over the datagram lane with silent stream
    /// fallback, or returns `undefined` (`None`) once no key is held or the tab is refused.
    #[wasm_bindgen(js_name = datagramReleaseKey)]
    pub fn datagram_release_key(&mut self, now_us: f64) -> Option<DatagramStep> {
        self.send_datagram_release_key(micros(now_us))
    }

    /// Releases one held non-modifier key over the datagram lane with silent stream fallback,
    /// or returns `undefined` (`None`) when none is held or the tab is refused.
    #[wasm_bindgen(js_name = datagramReleaseOrdinaryKey)]
    pub fn datagram_release_ordinary_key(&mut self, now_us: f64) -> Option<DatagramStep> {
        self.send_datagram_release_ordinary_key(micros(now_us))
    }

    /// Pops and seals the next orphaned reliable input action for the ordered Noise stream.
    /// Call after `datagramSilent(...)` or `StepKind.LaneEnded` to preserve Noise nonce order.
    #[wasm_bindgen(js_name = takeInputFallback)]
    pub fn take_input_fallback(&mut self) -> Result<Option<Vec<u8>>, JsValue> {
        self.next_input_fallback()
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// Plain JS object of page-side datagram reassembly counters, jitter, reorder grace, SRTT,
    /// and negotiated MTU. All values are pure numbers (allowlisted telemetry).
    #[wasm_bindgen(js_name = datagramStats)]
    pub fn datagram_stats(&self) -> JsValue {
        let json = self.datagram_stats_json();
        json_parse(&json)
    }

    /// Plain JS object of datagram input lane reliable window pressure (`reliableInFlight`,
    /// `reliableWaiting`, `srttUs`, `outstandingCap`) for adaptive pointer/wheel pump cadence.
    #[wasm_bindgen(js_name = datagramInputPressure)]
    pub fn datagram_input_pressure(&self) -> JsValue {
        let json = self.datagram_input_pressure_json();
        json_parse(&json)
    }

    #[wasm_bindgen(js_name = datagramInputCadenceMs)]
    pub fn datagram_input_cadence_ms(&self) -> f64 {
        let pressure = if self.refused {
            InputPressure::default()
        } else {
            self.session.datagram_input_pressure()
        };
        input_cadence_ms(pressure)
    }
}

impl GuestTab {
    pub(crate) fn next_input_fallback(
        &mut self,
    ) -> Result<Option<Vec<u8>>, rdx_guest::HandshakeError> {
        if self.refused {
            return Err(rdx_guest::HandshakeError::Failed);
        }
        self.session.take_input_fallback()
    }

    pub(crate) fn seal_mic_opus(
        &mut self,
        seq: u32,
        capture_us: u64,
        codec: u8,
        flags: u8,
        opus_bytes: &[u8],
    ) -> Result<MicPacket, rdx_guest::HandshakeError> {
        if self.refused || !self.host_offers_mic() {
            return Err(rdx_guest::HandshakeError::Failed);
        }
        const FLAG_RESET: u8 = 0x01;
        const FLAG_PAUSE: u8 = 0x02;
        if flags & !(FLAG_RESET | FLAG_PAUSE) != 0
            || opus_bytes.is_empty()
            || opus_bytes.len() > MAX_MIC_AUDIO
        {
            return Err(rdx_guest::HandshakeError::Malformed);
        }
        let codec_ok = codec == MIC_CODEC_OPUS_MONO_20MS
            || (codec == MIC_CODEC_OPUS_MONO_10MS && self.mic_accepts_10ms());
        if !codec_ok {
            return Err(rdx_guest::HandshakeError::Malformed);
        }
        let mic = MicAudio {
            seq,
            capture_us,
            codec,
            reset: flags & FLAG_RESET != 0,
            pause: flags & FLAG_PAUSE != 0,
            opus: opus_bytes.to_vec(),
        };
        if self.can_send_datagram_mic() {
            if let Some(bytes) = self.session.send_mic_datagram(&mic)? {
                return Ok(MicPacket {
                    is_datagram: true,
                    bytes,
                });
            }
        }
        let bytes = self.session.seal(&Media::MicAudio(mic))?;
        Ok(MicPacket {
            is_datagram: false,
            bytes,
        })
    }

    pub(crate) fn send_datagram_pointer_buttons(
        &mut self,
        x: u32,
        y: u32,
        buttons: u8,
        now_us: u64,
    ) -> Result<DatagramStep, rdx_guest::HandshakeError> {
        let media = self.build_button_pointer(x, y, buttons)?;
        let output = self.session.datagram_send_input(media, now_us)?;
        Ok(self.lane_step(output))
    }

    pub(crate) fn send_datagram_motion(
        &mut self,
        dx: i32,
        dy: i32,
        buttons: u8,
        now_us: u64,
    ) -> Result<DatagramStep, rdx_guest::HandshakeError> {
        let media = self.build_movement(dx, dy, buttons)?;
        let output = self.session.datagram_send_input(media, now_us)?;
        Ok(self.lane_step(output))
    }

    pub(crate) fn send_datagram_wheel(
        &mut self,
        dx: i32,
        dy: i32,
        now_us: u64,
    ) -> Result<DatagramStep, rdx_guest::HandshakeError> {
        let media = self.build_wheel_steps(dx, dy)?;
        let output = self.session.datagram_send_input(media, now_us)?;
        Ok(self.lane_step(output))
    }

    pub(crate) fn send_datagram_key(
        &mut self,
        code: &str,
        down: bool,
        repeat: bool,
        now_us: u64,
    ) -> Result<Option<DatagramStep>, rdx_guest::HandshakeError> {
        let Some((key, transition)) = self.next_key_media(code, down, repeat)? else {
            return Ok(None);
        };
        let output = self
            .session
            .datagram_send_input(Media::Key(Key { key, transition }), now_us)?;
        self.apply_key_transition(key, transition);
        Ok(Some(self.lane_step(output)))
    }

    pub(crate) fn send_datagram_release_key(&mut self, now_us: u64) -> Option<DatagramStep> {
        let key = self.next_release_key()?;
        self.datagram_release(key, now_us)
    }

    pub(crate) fn send_datagram_release_ordinary_key(
        &mut self,
        now_us: u64,
    ) -> Option<DatagramStep> {
        let key = self.next_release_where(|key| !key.is_modifier())?;
        self.datagram_release(key, now_us)
    }

    fn datagram_release(&mut self, key: PhysicalKey, now_us: u64) -> Option<DatagramStep> {
        if self.refused {
            return None;
        }
        self.held.remove(&key);
        let output = self
            .session
            .datagram_send_input(
                Media::Key(Key {
                    key,
                    transition: KeyTransition::Up,
                }),
                now_us,
            )
            .ok()?;
        Some(self.lane_step(output))
    }
    pub(crate) fn datagram_stats_json(&self) -> String {
        let stats = if self.refused {
            DatagramStats::default()
        } else {
            self.session.datagram_stats()
        };
        format!(
            concat!(
                r#"{{"framesComplete":{},"framesRecovered":{},"lossEvents":{},"#,
                r#""recoversSent":{},"shardsReceived":{},"shardsExpected":{},"#,
                r#""jitterUs":{},"reorderGraceUs":{},"srttUs":{},"datagramSize":{}}}"#,
            ),
            stats.frames_complete,
            stats.frames_recovered,
            stats.loss_events,
            stats.recovers_sent,
            stats.shards_received,
            stats.shards_expected,
            stats.jitter_us,
            stats.reorder_grace_us,
            stats.srtt_us,
            stats.datagram_size,
        )
    }

    pub(crate) fn datagram_input_pressure_json(&self) -> String {
        let pressure = if self.refused {
            InputPressure::default()
        } else {
            self.session.datagram_input_pressure()
        };
        format!(
            concat!(
                r#"{{"reliableInFlight":{},"reliableWaiting":{},"#,
                r#""srttUs":{},"outstandingCap":{}}}"#,
            ),
            pressure.reliable_in_flight,
            pressure.reliable_waiting,
            pressure.srtt_us,
            pressure.outstanding_cap,
        )
    }
    pub(crate) fn hello_webrtc(
        &mut self,
        attempt: u8,
        max: u16,
    ) -> Result<Vec<u8>, rdx_guest::HandshakeError> {
        if self.refused {
            return Err(rdx_guest::HandshakeError::Failed);
        }
        self.session.datagram_hello_webrtc(attempt, max)
    }

    /// Each frame through the same checks as a stream frame's. A frame the tab cannot hand its decoder ends the
    /// attempt with SILENT `damaged`, not the session: the stream carries video again from the host's SWITCH back.
    fn lane_step(&mut self, output: LaneOutput) -> DatagramStep {
        let LaneOutput {
            datagrams,
            frames,
            sounds,
            mut stream_inputs,
            mut stream,
            wake_at,
        } = output;
        let mut steps = VecDeque::new();
        for video in frames {
            let step = self.video_step(video);
            if step.kind == StepKind::Refused {
                if stream.is_none() {
                    if let Ok((extra_inputs, silent)) =
                        self.session.datagram_silent_with_fallback(Silence::Damaged)
                    {
                        stream_inputs.extend(extra_inputs);
                        stream = Some(silent);
                    }
                }
                break;
            }
            steps.push_back(step);
        }
        let wake_at = if stream.is_some() {
            self.session.datagram_wake()
        } else {
            wake_at
        };
        DatagramStep {
            replies: datagrams.into(),
            frames: steps,
            sounds: sounds.into_iter().map(sound_step).collect(),
            stream_inputs: stream_inputs.into(),
            stream,
            wake_at,
        }
    }

    /// A lane message the reader took from the stream, as its step.
    pub(crate) fn lane_message(step: LaneStep) -> Step {
        match step {
            LaneStep::Answered => Step::of(StepKind::LaneAnswered, Vec::new()),
            LaneStep::Refused(refusal) => Step {
                lane_reason: refusal_code(refusal),
                ..Step::of(StepKind::LaneRefused, Vec::new())
            },
            LaneStep::KeysFailed(silent) => Step::of(StepKind::LaneKeysFailed, silent),
            LaneStep::Switched { from } => Step {
                lane_from: Some(from),
                ..Step::of(StepKind::LaneSwitched, Vec::new())
            },
            LaneStep::Ended { reason, from } => Step {
                lane_reason: fallback_code(reason),
                lane_from: from,
                ..Step::of(StepKind::LaneEnded, Vec::new())
            },
        }
    }
}

fn refusal_code(refusal: Refusal) -> u8 {
    refusal as u8
}

fn fallback_code(fallback: Fallback) -> u8 {
    fallback as u8
}

pub(crate) fn input_cadence_ms(pressure: InputPressure) -> f64 {
    const MOTION_EVERY_MS: f64 = 8.0;
    const MOTION_PRESSURE_MAX_MS: f64 = 50.0;
    if pressure.outstanding_cap == 0 {
        return MOTION_EVERY_MS;
    }
    let cap = pressure.outstanding_cap as f64;
    let in_flight = pressure.reliable_in_flight as f64;
    let waiting = pressure.reliable_waiting as f64;
    let srtt_ms = (pressure.srtt_us as f64) / 1000.0;
    let srtt_paced = if srtt_ms > 0.0 {
        srtt_ms / (cap * 0.75)
    } else {
        0.0
    };
    if waiting > 0.0 {
        let waiting_paced = MOTION_EVERY_MS * 2.0 + waiting * 2.0;
        return MOTION_PRESSURE_MAX_MS.min(srtt_paced.max(waiting_paced));
    }
    if in_flight >= cap * 0.5 && srtt_paced > MOTION_EVERY_MS {
        return MOTION_PRESSURE_MAX_MS.min(srtt_paced);
    }
    MOTION_EVERY_MS
}

/// A sound packet by either path, as a stream sound's step.
pub(crate) fn sound_step(sound: Sound) -> Step {
    Step {
        reset: sound.reset,
        pause: sound.pause,
        sound_seq: Some(sound.seq),
        ..Step::of(StepKind::Sound, sound.opus)
    }
}

/// What one datagram or timer call gave the page. Each `next…` takes one item, `undefined` once there are none.
#[wasm_bindgen]
pub struct DatagramStep {
    replies: VecDeque<Vec<u8>>,
    frames: VecDeque<Step>,
    sounds: VecDeque<Step>,
    stream_inputs: VecDeque<Vec<u8>>,
    stream: Option<Vec<u8>>,
    wake_at: Option<u64>,
}

#[wasm_bindgen]
impl DatagramStep {
    /// The next datagram to send back on the carrier at once: a PONG, a FEEDBACK, a NACK, an INPUT or a RECOVER.
    #[wasm_bindgen(js_name = nextReply)]
    pub fn next_reply(&mut self) -> Option<Vec<u8>> {
        self.replies.pop_front()
    }

    /// The next video frame for the decoder, in id order, as a `StepKind.Video` step whose `frame` the page says
    /// `shown` for as for a stream frame.
    #[wasm_bindgen(js_name = nextFrame)]
    pub fn next_frame(&mut self) -> Option<Step> {
        self.frames.pop_front()
    }

    /// The next sound packet, as a `StepKind.Sound` step; playout drops one whose `soundSeq` is not above the last
    /// it played, by either path (§5.7).
    #[wasm_bindgen(js_name = nextSound)]
    pub fn next_sound(&mut self) -> Option<Step> {
        self.sounds.pop_front()
    }

    /// The next sealed Noise stream fallback input message, emitted strictly BEFORE `stream()`
    /// (`SILENT`) so Noise nonces match WebSocket transmit order.
    #[wasm_bindgen(js_name = nextStreamInput)]
    pub fn next_stream_input(&mut self) -> Option<Vec<u8>> {
        self.stream_inputs.pop_front()
    }

    /// A sealed SILENT to send on the stream now: the attempt failed and the page waits for the host's OVER or
    /// SWITCH back. Moves the bytes out, so a second call is `undefined`.
    pub fn stream(&mut self) -> Option<Vec<u8>> {
        self.stream.take()
    }

    /// When to call `datagramTimer` next at the latest, on the page's clock in µs; `undefined` when nothing waits.
    #[wasm_bindgen(getter = wakeAt)]
    pub fn wake_at(&self) -> Option<f64> {
        self.wake_at.map(|at| at as f64)
    }
}

/// One sealed viewer-to-host microphone packet returned by [`GuestTab::send_mic_opus`].
/// Send `bytes()` over the active datagram carrier (WebTransport / WebRTC DataChannel) when
/// `isDatagram` is true, or over the ordered Noise WebSocket stream when `isDatagram` is false.
#[wasm_bindgen]
pub struct MicPacket {
    is_datagram: bool,
    bytes: Vec<u8>,
}

#[wasm_bindgen]
impl MicPacket {
    #[wasm_bindgen(getter = isDatagram)]
    pub fn is_datagram(&self) -> bool {
        self.is_datagram
    }

    /// Moves the sealed bytes out, so a second call is empty.
    pub fn bytes(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes)
    }
}
