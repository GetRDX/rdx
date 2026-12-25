//! Guest datagram input lane (L4): coalesced latest pointer moves with proactive tail repeats,
//! piggybacked reliable discrete actions (keys, button edges, relative motion, wheel) up to
//! [`INPUT_OUTSTANDING`] unacked items per datagram with cumulative [`InputAck`] and fast
//! retransmit, and automatic silent fallback to the ordered Noise stream on stall or teardown.
//!
//! Mirrors Direct v2's `viewer/lane.rs` and `host/lane.rs`, carrying guest `Media` input payloads
//! inside encrypted `INPUT` (0x21) / `INPUT_ACK` (0x22) datagrams under `GUEST_VFLAGS = 0xC0`.

use std::collections::VecDeque;

use crate::{decode, encode, Media, Motion, Wheel};

pub(crate) const INPUT_VERSION: u8 = 1;
/// Maximum reliable discrete actions piggybacked in one `INPUT` datagram.
pub(crate) const INPUT_OUTSTANDING: usize = 16;
/// Maximum waiting reliable actions queued behind the in-flight window before falling back to stream.
pub(crate) const INPUT_WAITING: usize = 64;
/// Maximum items in one `INPUT` datagram (`INPUT_OUTSTANDING` reliable + 1 latest).
pub(crate) const INPUT_MAX_ITEMS: usize = INPUT_OUTSTANDING + 1;
/// Minimum `INPUT` body: 2-byte header + 10-byte item header + smallest 4-byte `Media::Key`.
pub(crate) const INPUT_MIN_BODY: usize = 2 + 10 + 4;
/// Fixed length of an `INPUT_ACK` body (12 bytes).
pub(crate) const INPUT_ACK_BODY: usize = 12;
/// Maximum inner guest `Media` payload bytes in one input item (ButtonPointer/Motion = 6 B).
const MAX_ITEM_PAYLOAD: usize = 16;

/// Minimum pacing interval for coalesced latest pointer moves (2 ms).
pub(crate) const INPUT_POINTER_INTERVAL_US: u64 = 2_000;
/// Proactive tail-repeat offsets after a latest pointer move (+4 ms, +16 ms).
pub(crate) const INPUT_POINTER_REPEATS_US: [u64; 2] = [4_000, 16_000];
/// Minimum base retransmit interval for reliable input (3 ms).
pub(crate) const INPUT_RETX_MIN_US: u64 = 3_000;
/// Maximum base retransmit interval for reliable input (500 ms, well below `INPUT_STALL_MIN_US`).
pub(crate) const INPUT_RETX_MAX_US: u64 = 500_000;
/// Cap for exponential backoff on consecutive unacked retransmits (1 s, monotonic above base cap).
pub(crate) const INPUT_RETX_BACKOFF_MAX_US: u64 = 1_000_000;
/// Minimum stall threshold before input silently falls back to the ordered Noise stream (1.5 s).
pub(crate) const INPUT_STALL_MIN_US: u64 = 1_500_000;
/// Maximum RTT-scaled stall threshold (5 s).
pub(crate) const INPUT_STALL_MAX_US: u64 = 5_000_000;

/// Snapshot of the datagram input lane's current reliable window occupancy and RTT, allowing
/// callers to adapt input pump cadence before saturating the active window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputPressure {
    pub reliable_in_flight: u32,
    pub reliable_waiting: u32,
    pub srtt_us: u64,
    pub outstanding_cap: u32,
}

impl InputPressure {
    pub(crate) fn idle(srtt_us: u64) -> Self {
        Self {
            reliable_in_flight: 0,
            reliable_waiting: 0,
            srtt_us,
            outstanding_cap: INPUT_OUTSTANDING as u32,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum InputClass {
    Latest = 0,
    Reliable = 1,
}

impl InputClass {
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Latest),
            1 => Some(Self::Reliable),
            _ => None,
        }
    }
}

/// Cumulative host acknowledgement of processed `INPUT` datagram items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InputAck {
    pub(crate) acked_lane_seq: u32,
    pub(crate) acked_order: u32,
    pub(crate) backpressure: bool,
}

impl InputAck {
    pub(crate) fn encode(&self) -> [u8; INPUT_ACK_BODY] {
        let mut out = [0u8; INPUT_ACK_BODY];
        out[0..4].copy_from_slice(&self.acked_lane_seq.to_be_bytes());
        out[4..8].copy_from_slice(&self.acked_order.to_be_bytes());
        out[8] = u8::from(self.backpressure);
        out
    }

    pub(crate) fn decode(body: &[u8]) -> Option<Self> {
        if body.len() != INPUT_ACK_BODY || body[8] > 1 || body[9..12] != [0, 0, 0] {
            return None;
        }
        Some(Self {
            acked_lane_seq: u32::from_be_bytes([body[0], body[1], body[2], body[3]]),
            acked_order: u32::from_be_bytes([body[4], body[5], body[6], body[7]]),
            backpressure: body[8] == 1,
        })
    }
}

/// One decoded input item from an `INPUT` datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecodedInput {
    pub(crate) class: InputClass,
    pub(crate) order: u32,
    pub(crate) lane_seq: u32,
    pub(crate) media: Media,
}

/// Whether `media` is an allowed guest input action on the datagram lane.
pub(crate) fn is_input_media(media: &Media) -> bool {
    matches!(
        media,
        Media::Pointer(_)
            | Media::ButtonPointer(_)
            | Media::Motion(_)
            | Media::Wheel(_)
            | Media::Key(_)
    )
}

/// Only absolute pointer moves (without button edges) may be tagged `Latest`; keys, wheel, and
/// relative motion must always be `Reliable`.
fn allows_latest(media: &Media) -> bool {
    matches!(media, Media::Pointer(_) | Media::ButtonPointer(_))
}

fn push_item(body: &mut Vec<u8>, class: InputClass, order: u32, lane_seq: u32, payload: &[u8]) {
    body.push(class as u8);
    body.extend_from_slice(&order.to_be_bytes());
    body.extend_from_slice(&lane_seq.to_be_bytes());
    body.push(payload.len() as u8);
    body.extend_from_slice(payload);
}

/// Parses and validates an `INPUT` datagram body: strict version, bounded item count, strictly
/// ascending non-zero `order`, contiguous reliable `lane_seq`, allowed input `Media` variants,
/// and valid class labeling.
pub(crate) fn decode_input_body(body: &[u8]) -> Option<Vec<DecodedInput>> {
    if body.len() < INPUT_MIN_BODY || body[0] != INPUT_VERSION {
        return None;
    }
    let count = usize::from(body[1]);
    if count == 0 || count > INPUT_MAX_ITEMS {
        return None;
    }
    let mut items = Vec::with_capacity(count);
    let mut offset = 2usize;
    let mut prev_order = 0u32;
    let mut prev_reliable_seq: Option<u32> = None;
    let mut latest_seen = false;
    for _ in 0..count {
        let header = body.get(offset..offset + 10)?;
        let class = InputClass::from_byte(header[0])?;
        let order = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
        let lane_seq = u32::from_be_bytes([header[5], header[6], header[7], header[8]]);
        let len = usize::from(header[9]);
        offset += 10;
        if order == 0 || order <= prev_order || len == 0 || len > MAX_ITEM_PAYLOAD {
            return None;
        }
        let payload = body.get(offset..offset + len)?;
        offset += len;
        let media = decode(payload).ok()?;
        if !is_input_media(&media) {
            return None;
        }
        match class {
            InputClass::Latest => {
                if lane_seq != 0 || latest_seen || !allows_latest(&media) {
                    return None;
                }
                latest_seen = true;
            }
            InputClass::Reliable => {
                if lane_seq == 0 {
                    return None;
                }
                if let Some(prev) = prev_reliable_seq {
                    if lane_seq != prev.checked_add(1)? {
                        return None;
                    }
                }
                prev_reliable_seq = Some(lane_seq);
            }
        }
        prev_order = order;
        items.push(DecodedInput {
            class,
            order,
            lane_seq,
            media,
        });
    }
    if offset != body.len() {
        return None;
    }
    Some(items)
}

#[derive(Debug, Clone)]
struct ReliableItem {
    order: u32,
    lane_seq: u32,
    media: Media,
    payload: Vec<u8>,
    first_sent: Option<u64>,
    retransmitted: bool,
}

#[derive(Debug, Clone)]
enum WaitingItem {
    Reliable {
        media: Media,
        payload: Vec<u8>,
        /// False for button-edge `Motion` items (and all non-`Motion`/non-`Wheel` actions) so a
        /// subsequent `Motion` never merges across a button transition boundary.
        coalescable: bool,
    },
    Latest {
        payload: Vec<u8>,
    },
}

#[derive(Debug, Clone)]
struct LatestItem {
    order: u32,
    payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SenderState {
    Ready,
    Stalled,
}

/// Outcome of [`InputSender::on_timer`].
#[derive(Debug, Default)]
pub(crate) struct InputTimerOutput {
    /// An `INPUT` body to seal and send on the datagram carrier now.
    pub(crate) body: Option<Vec<u8>>,
    /// Unacked reliable actions to replay on the ordered Noise stream after a stall.
    pub(crate) fallback: Vec<Media>,
}

/// Outcome of [`InputSender::on_ack`].
#[derive(Debug, Default)]
pub(crate) struct InputAckOutput {
    /// An `INPUT` body to seal and send immediately when waiting items enter the active window.
    pub(crate) body: Option<Vec<u8>>,
    /// Updated E2E `input_srtt_us` when this ACK carried an unambiguous (non-retransmitted) RTT
    /// sample, so `PageAttempt` can refresh E2E `srtt_us` alongside `GuestPing.srtt_us`.
    pub(crate) fresh_srtt_us: Option<u64>,
    /// Unacked reliable actions to replay on the ordered Noise stream if sequence numbers exhaust.
    pub(crate) fallback: Vec<Media>,
}

fn coalesce_deltas(ax: i16, ay: i16, bx: i16, by: i16) -> Option<(i16, i16)> {
    if i32::from(ax) * i32::from(bx) < 0 || i32::from(ay) * i32::from(by) < 0 {
        return None;
    }
    let dx = i16::try_from(i32::from(ax) + i32::from(bx)).ok()?;
    let dy = i16::try_from(i32::from(ay) + i32::from(by)).ok()?;
    Some((dx, dy))
}

fn encode_item_payload(media: &Media) -> Option<Vec<u8>> {
    let payload = encode(media).ok()?;
    (!payload.is_empty() && payload.len() <= MAX_ITEM_PAYLOAD).then_some(payload)
}

fn try_coalesce_waiting(
    prev: &Media,
    prev_coalescable: bool,
    next: &Media,
    next_coalescable: bool,
) -> Option<Media> {
    if !prev_coalescable || !next_coalescable {
        return None;
    }
    match (prev, next) {
        (Media::Motion(a), Media::Motion(b)) if a.buttons() == b.buttons() => {
            let (dx, dy) = coalesce_deltas(a.dx(), a.dy(), b.dx(), b.dy())?;
            Motion::new(dx, dy, a.buttons()).map(Media::Motion)
        }
        (Media::Wheel(a), Media::Wheel(b)) => {
            let (dx, dy) = coalesce_deltas(a.dx(), a.dy(), b.dx(), b.dy())?;
            Wheel::new(dx, dy).map(Media::Wheel)
        }
        _ => None,
    }
}

/// Page/viewer-side input lane state for one active datagram attempt.
pub(crate) struct InputSender {
    state: SenderState,
    order_counter: u32,
    reliable_counter: u32,
    /// Active in-flight window (`len() <= INPUT_OUTSTANDING`), with contiguous `order` & `lane_seq`.
    in_flight: VecDeque<ReliableItem>,
    /// Pre-sequence waiting queue behind a saturated active window (`waiting_reliable <= INPUT_WAITING`).
    waiting: VecDeque<WaitingItem>,
    waiting_reliable: usize,
    latest: Option<LatestItem>,
    last_pointer_buttons: Option<u8>,
    last_latest_sent: Option<u64>,
    latest_due: Option<u64>,
    repeats: Vec<u64>,
    retransmit_at: Option<u64>,
    retransmit_interval: u64,
    /// Karn's rule: retain backed-off RTO across ambiguous retransmitted ACKs until an
    /// unambiguous RTT sample arrives.
    backed_off: bool,
    last_progress: u64,
    acked_lane_seq: u32,
    input_srtt_us: Option<u64>,
    input_rtt_var_us: Option<u64>,
}

impl Default for InputSender {
    fn default() -> Self {
        Self {
            state: SenderState::Ready,
            order_counter: 0,
            reliable_counter: 0,
            in_flight: VecDeque::new(),
            waiting: VecDeque::new(),
            waiting_reliable: 0,
            latest: None,
            last_pointer_buttons: None,
            last_latest_sent: None,
            latest_due: None,
            repeats: Vec::new(),
            retransmit_at: None,
            retransmit_interval: INPUT_RETX_MIN_US,
            backed_off: false,
            last_progress: 0,
            acked_lane_seq: 0,
            input_srtt_us: None,
            input_rtt_var_us: None,
        }
    }
}

impl InputSender {
    pub(crate) fn is_ready(&self) -> bool {
        self.state == SenderState::Ready && self.waiting_reliable < INPUT_WAITING
    }

    pub(crate) fn pressure(&self, srtt_us: Option<u64>) -> InputPressure {
        InputPressure {
            reliable_in_flight: self.in_flight.len() as u32,
            reliable_waiting: self.waiting_reliable as u32,
            srtt_us: srtt_us.or(self.input_srtt_us).unwrap_or(0),
            outstanding_cap: INPUT_OUTSTANDING as u32,
        }
    }

    fn outstanding(&self) -> usize {
        self.in_flight
            .iter()
            .filter(|item| item.first_sent.is_some())
            .count()
    }

    /// Jitter-aware RFC 6298 base RTO: `(srtt + 4 * rtt_var).max(srtt * 3 / 2).clamp(3 ms, 500 ms)`.
    fn base_interval(&self, srtt_us: Option<u64>) -> u64 {
        let srtt = srtt_us.or(self.input_srtt_us).unwrap_or(0);
        let rtt_var = self.input_rtt_var_us.unwrap_or(0);
        let with_var = srtt.saturating_add(rtt_var.saturating_mul(4));
        let scaled = srtt.saturating_mul(3).saturating_div(2);
        with_var
            .max(scaled)
            .clamp(INPUT_RETX_MIN_US, INPUT_RETX_MAX_US)
    }

    /// Karn's rule: retain backed-off RTO across ambiguous ACKs until an unambiguous RTT arrives.
    fn next_retransmit_interval(&self, srtt_us: Option<u64>) -> u64 {
        let base = self.base_interval(srtt_us);
        if self.backed_off {
            self.retransmit_interval.max(base)
        } else {
            base
        }
    }

    fn stall_timeout(&self, srtt_us: Option<u64>) -> u64 {
        let srtt = srtt_us.or(self.input_srtt_us).unwrap_or(0);
        srtt.saturating_mul(8)
            .clamp(INPUT_STALL_MIN_US, INPUT_STALL_MAX_US)
    }

    /// Queues one guest input `Media` on the datagram lane. Returns `Ok(Some(body))` when an
    /// `INPUT` datagram should be sealed immediately, `Ok(None)` when a latest pointer move was
    /// coalesced until its 2 ms boundary or a waiting item queued behind a saturated window, or
    /// `Err(media)` when the lane is stalled/full or cannot take this action (caller silently falls
    /// back to the ordered Noise stream).
    pub(crate) fn send(
        &mut self,
        now: u64,
        media: Media,
        srtt_us: Option<u64>,
    ) -> Result<Option<Vec<u8>>, Media> {
        if self.state != SenderState::Ready || !is_input_media(&media) {
            return Err(media);
        }
        let class = self.classify(&media);
        let prev_buttons = self.last_pointer_buttons;
        let next_coalescable = match &media {
            Media::Motion(motion) => prev_buttons == Some(motion.buttons().bits()),
            Media::Wheel(_) => true,
            _ => false,
        };

        // When the active 16-item reliable window is saturated, keep incoming items pre-sequence in
        // `self.waiting`, coalesce compatible consecutive waiting Motion/Wheel deltas without
        // burning `order`/`lane_seq`, and do NOT emit a redundant 16-item datagram.
        if self.in_flight.len() >= INPUT_OUTSTANDING {
            match class {
                InputClass::Reliable => {
                    if let Some(WaitingItem::Reliable {
                        media: prev_media,
                        payload: prev_payload,
                        coalescable: prev_coalescable,
                    }) = self.waiting.back_mut()
                    {
                        if let Some(merged) = try_coalesce_waiting(
                            prev_media,
                            *prev_coalescable,
                            &media,
                            next_coalescable,
                        ) {
                            if let Some(merged_payload) = encode_item_payload(&merged) {
                                *prev_media = merged;
                                *prev_payload = merged_payload;
                                self.record_buttons(&media);
                                return Ok(None);
                            }
                        }
                    }
                    if self.waiting_reliable >= INPUT_WAITING {
                        return Err(media);
                    }
                    let Some(payload) = encode_item_payload(&media) else {
                        return Err(media);
                    };
                    self.record_buttons(&media);
                    self.waiting.push_back(WaitingItem::Reliable {
                        media,
                        payload,
                        coalescable: next_coalescable,
                    });
                    self.waiting_reliable += 1;
                    return Ok(None);
                }
                InputClass::Latest if !self.waiting.is_empty() => {
                    let Some(payload) = encode_item_payload(&media) else {
                        return Err(media);
                    };
                    self.record_buttons(&media);
                    self.latest = None;
                    self.latest_due = None;
                    self.repeats.clear();
                    self.waiting
                        .retain(|item| !matches!(item, WaitingItem::Latest { .. }));
                    self.waiting.push_back(WaitingItem::Latest { payload });
                    return Ok(None);
                }
                InputClass::Latest => {}
            }
        }

        let Some(next_order) = self.order_counter.checked_add(1) else {
            self.state = SenderState::Stalled;
            return Err(media);
        };
        let next_reliable_seq = if class == InputClass::Reliable {
            let Some(seq) = self.reliable_counter.checked_add(1) else {
                self.state = SenderState::Stalled;
                return Err(media);
            };
            Some(seq)
        } else {
            None
        };
        let Some(payload) = encode_item_payload(&media) else {
            return Err(media);
        };

        // Commit state updates only after all checks pass.
        self.record_buttons(&media);
        self.order_counter = next_order;
        match class {
            InputClass::Reliable => {
                if self.in_flight.is_empty() {
                    self.last_progress = now;
                }
                let lane_seq = next_reliable_seq.expect("checked");
                self.reliable_counter = lane_seq;
                self.in_flight.push_back(ReliableItem {
                    order: next_order,
                    lane_seq,
                    media,
                    payload,
                    first_sent: None,
                    retransmitted: false,
                });
                Ok(self.build_datagram(now, false, srtt_us))
            }
            InputClass::Latest => {
                self.latest = Some(LatestItem {
                    order: next_order,
                    payload,
                });
                self.repeats = INPUT_POINTER_REPEATS_US
                    .iter()
                    .map(|delay| now.saturating_add(*delay))
                    .collect();
                let due_now = self
                    .last_latest_sent
                    .is_none_or(|last| now.saturating_sub(last) >= INPUT_POINTER_INTERVAL_US);
                if due_now {
                    Ok(self.build_datagram(now, false, srtt_us))
                } else {
                    let last = self.last_latest_sent.unwrap_or(now);
                    self.latest_due = Some(last.saturating_add(INPUT_POINTER_INTERVAL_US));
                    Ok(None)
                }
            }
        }
    }

    fn classify(&self, media: &Media) -> InputClass {
        let buttons = match media {
            Media::ButtonPointer(pointer) => Some(pointer.buttons.bits()),
            Media::Pointer(pointer) => Some(u8::from(pointer.down)),
            _ => None,
        };
        if buttons.is_some() && self.last_pointer_buttons == buttons {
            InputClass::Latest
        } else {
            InputClass::Reliable
        }
    }

    fn record_buttons(&mut self, media: &Media) {
        match media {
            Media::ButtonPointer(pointer) => {
                self.last_pointer_buttons = Some(pointer.buttons.bits());
            }
            Media::Pointer(pointer) => {
                self.last_pointer_buttons = Some(u8::from(pointer.down));
            }
            Media::Motion(motion) => {
                self.last_pointer_buttons = Some(motion.buttons().bits());
            }
            _ => {}
        }
    }

    /// Promotes pre-sequence waiting items into `self.in_flight` (up to `INPUT_OUTSTANDING`) and
    /// `self.latest` in strict FIFO order, assigning contiguous `order` and `lane_seq`. Returns
    /// `Ok(promoted_any)` or `Err(())` if `order`/`lane_seq` counters overflow.
    fn promote_waiting(&mut self, now: u64) -> Result<bool, ()> {
        let mut promoted = false;
        while let Some(front) = self.waiting.front() {
            match front {
                WaitingItem::Reliable { .. } => {
                    if self.in_flight.len() >= INPUT_OUTSTANDING {
                        break;
                    }
                    let Some(next_order) = self.order_counter.checked_add(1) else {
                        return Err(());
                    };
                    let Some(next_seq) = self.reliable_counter.checked_add(1) else {
                        return Err(());
                    };
                    let Some(WaitingItem::Reliable { media, payload, .. }) =
                        self.waiting.pop_front()
                    else {
                        unreachable!();
                    };
                    self.waiting_reliable -= 1;
                    self.order_counter = next_order;
                    self.reliable_counter = next_seq;
                    if self.in_flight.is_empty() {
                        self.last_progress = now;
                    }
                    self.in_flight.push_back(ReliableItem {
                        order: next_order,
                        lane_seq: next_seq,
                        media,
                        payload,
                        first_sent: None,
                        retransmitted: false,
                    });
                    promoted = true;
                }
                WaitingItem::Latest { .. } => {
                    let Some(next_order) = self.order_counter.checked_add(1) else {
                        return Err(());
                    };
                    let Some(WaitingItem::Latest { payload }) = self.waiting.pop_front() else {
                        unreachable!();
                    };
                    self.order_counter = next_order;
                    self.latest = Some(LatestItem {
                        order: next_order,
                        payload,
                    });
                    self.latest_due = None;
                    self.repeats = INPUT_POINTER_REPEATS_US
                        .iter()
                        .map(|delay| now.saturating_add(*delay))
                        .collect();
                    promoted = true;
                }
            }
        }
        Ok(promoted)
    }

    fn build_datagram(
        &mut self,
        now: u64,
        retransmit: bool,
        srtt_us: Option<u64>,
    ) -> Option<Vec<u8>> {
        let mut body = Vec::with_capacity(2 + INPUT_MAX_ITEMS * 16);
        body.push(INPUT_VERSION);
        body.push(0); // item count placeholder
        let mut count = 0usize;
        let mut latest_order = self.latest.as_ref().map(|latest| latest.order);
        let window = self.in_flight.len().min(INPUT_OUTSTANDING);
        for index in 0..window {
            if latest_order.is_some_and(|order| order < self.in_flight[index].order) {
                latest_order = None;
                count += self.push_latest(&mut body, now);
            }
            self.push_reliable(&mut body, index, now, retransmit);
            count += 1;
        }
        if latest_order.is_some() {
            count += self.push_latest(&mut body, now);
        }
        if count == 0 {
            return None;
        }
        body[1] = count as u8;
        if self.outstanding() > 0 && (self.retransmit_at.is_none() || retransmit) {
            if !retransmit {
                self.retransmit_interval = self.next_retransmit_interval(srtt_us);
            }
            self.retransmit_at = Some(now.saturating_add(self.retransmit_interval));
        }
        Some(body)
    }

    fn push_reliable(&mut self, body: &mut Vec<u8>, index: usize, now: u64, retransmit: bool) {
        let item = &mut self.in_flight[index];
        push_item(
            body,
            InputClass::Reliable,
            item.order,
            item.lane_seq,
            &item.payload,
        );
        if item.first_sent.is_none() {
            item.first_sent = Some(now);
        } else if retransmit {
            item.retransmitted = true;
        }
    }

    fn push_latest(&mut self, body: &mut Vec<u8>, now: u64) -> usize {
        let Some(latest) = self.latest.as_ref() else {
            return 0;
        };
        push_item(body, InputClass::Latest, latest.order, 0, &latest.payload);
        self.last_latest_sent = Some(now);
        self.latest_due = None;
        1
    }

    /// Processes a host `INPUT_ACK`. Promotes waiting items into newly freed slots of the active
    /// 16-item window and returns `body: Some(...)` to flush them immediately, plus any fresh
    /// unambiguous E2E RTT sample.
    pub(crate) fn on_ack(
        &mut self,
        now: u64,
        ack: InputAck,
        srtt_us: Option<u64>,
    ) -> InputAckOutput {
        if self.state != SenderState::Ready {
            return InputAckOutput::default();
        }
        let before = self.in_flight.len();
        let mut newest_sample = None;
        while self
            .in_flight
            .front()
            .is_some_and(|item| item.lane_seq <= ack.acked_lane_seq)
        {
            let item = self.in_flight.pop_front().expect("front");
            if let (Some(sent), false) = (item.first_sent, item.retransmitted) {
                newest_sample = Some(now.saturating_sub(sent));
            }
        }
        let acked = before - self.in_flight.len();
        let mut fresh_srtt_us = None;
        if let Some(sample) = newest_sample.filter(|s| *s > 0) {
            match (self.input_srtt_us, self.input_rtt_var_us) {
                (Some(prev_srtt), Some(prev_var)) => {
                    let abs_diff = sample.abs_diff(prev_srtt);
                    let next_var = (prev_var.saturating_mul(3).saturating_add(abs_diff)) / 4;
                    let diff = sample as i64 - prev_srtt as i64;
                    let next_srtt = (prev_srtt as i64 + diff / 8).max(1) as u64;
                    self.input_rtt_var_us = Some(next_var);
                    self.input_srtt_us = Some(next_srtt);
                }
                _ => {
                    self.input_srtt_us = Some(sample);
                    self.input_rtt_var_us = Some(sample / 2);
                }
            }
            self.backed_off = false;
            fresh_srtt_us = self.input_srtt_us;
        }
        let effective_srtt = fresh_srtt_us.or(srtt_us);
        let latest_acked = self
            .latest
            .as_ref()
            .is_some_and(|latest| latest.order <= ack.acked_order);
        if latest_acked {
            self.latest = None;
            self.repeats.clear();
        }
        if acked > 0 || latest_acked || ack.acked_lane_seq > self.acked_lane_seq {
            self.last_progress = now;
            self.retransmit_interval = self.next_retransmit_interval(effective_srtt);
            self.retransmit_at =
                (self.outstanding() > 0).then(|| now.saturating_add(self.retransmit_interval));
        }
        self.acked_lane_seq = self.acked_lane_seq.max(ack.acked_lane_seq);
        let promoted = match self.promote_waiting(now) {
            Ok(promoted) => promoted,
            Err(()) => {
                self.state = SenderState::Stalled;
                return InputAckOutput {
                    body: None,
                    fresh_srtt_us,
                    fallback: self.drain_unacked(),
                };
            }
        };
        let body = promoted
            .then(|| self.build_datagram(now, false, effective_srtt))
            .flatten();
        InputAckOutput {
            body,
            fresh_srtt_us,
            fallback: Vec::new(),
        }
    }

    pub(crate) fn next_deadline(&self, srtt_us: Option<u64>) -> Option<u64> {
        if self.state != SenderState::Ready {
            return None;
        }
        let mut next = [
            self.latest_due,
            self.retransmit_at,
            self.repeats.iter().copied().min(),
        ]
        .into_iter()
        .flatten()
        .min();
        if self.outstanding() > 0 {
            let fail_at = self
                .last_progress
                .saturating_add(self.stall_timeout(srtt_us));
            next = Some(next.map_or(fail_at, |at| at.min(fail_at)));
        }
        next
    }

    pub(crate) fn on_timer(&mut self, now: u64, srtt_us: Option<u64>) -> InputTimerOutput {
        if self.state != SenderState::Ready {
            return InputTimerOutput::default();
        }
        if self.outstanding() > 0
            && now.saturating_sub(self.last_progress) >= self.stall_timeout(srtt_us)
        {
            self.state = SenderState::Stalled;
            let fallback = self.drain_unacked();
            return InputTimerOutput {
                body: None,
                fallback,
            };
        }
        let repeat_due = self.repeats.iter().any(|at| now >= *at);
        if repeat_due {
            self.repeats.retain(|at| now < *at);
        }
        let boundary_due = self.latest_due.is_some_and(|at| now >= at);
        if boundary_due {
            self.latest_due = None;
        }
        if self.retransmit_at.is_some_and(|at| now >= at) {
            self.retransmit_at = None;
            self.backed_off = true;
            let base = self.base_interval(srtt_us);
            self.retransmit_interval = self
                .retransmit_interval
                .max(base)
                .saturating_mul(2)
                .clamp(base, INPUT_RETX_BACKOFF_MAX_US);
            return InputTimerOutput {
                body: self.build_datagram(now, true, srtt_us),
                fallback: Vec::new(),
            };
        }
        if boundary_due || (repeat_due && self.latest.is_some()) {
            return InputTimerOutput {
                body: self.build_datagram(now, false, srtt_us),
                fallback: Vec::new(),
            };
        }
        InputTimerOutput::default()
    }

    /// Drains every remaining unacked reliable input action (in ascending causal order) and clears
    /// pending latest/repeat timers, so they can be replayed on the ordered Noise stream on stall
    /// or datagram teardown.
    pub(crate) fn drain_unacked(&mut self) -> Vec<Media> {
        self.latest = None;
        self.latest_due = None;
        self.repeats.clear();
        self.retransmit_at = None;
        let mut out: Vec<Media> = self.in_flight.drain(..).map(|item| item.media).collect();
        for item in self.waiting.drain(..) {
            if let WaitingItem::Reliable { media, .. } = item {
                out.push(media);
            }
        }
        self.waiting_reliable = 0;
        out
    }

    /// Marks the lane stalled and drains every remaining unacked reliable action in causal order.
    pub(crate) fn stall_and_drain(&mut self) -> Vec<Media> {
        self.state = SenderState::Stalled;
        self.drain_unacked()
    }
}

/// Host-side input lane receiver for one active datagram attempt.
pub(crate) struct InputReceiver {
    next_lane_seq: u32,
    last_order: u32,
}

impl Default for InputReceiver {
    fn default() -> Self {
        Self {
            next_lane_seq: 1,
            last_order: 0,
        }
    }
}

impl InputReceiver {
    pub(crate) fn process(&mut self, items: Vec<DecodedInput>) -> (Vec<Media>, InputAck) {
        let mut accepted = Vec::with_capacity(items.len());
        for item in items {
            if item.order <= self.last_order {
                continue;
            }
            if item.class == InputClass::Reliable && item.lane_seq != self.next_lane_seq {
                break;
            }
            self.last_order = item.order;
            if item.class == InputClass::Reliable {
                self.next_lane_seq = self.next_lane_seq.saturating_add(1);
            }
            accepted.push(item.media);
        }
        let ack = InputAck {
            acked_lane_seq: self.next_lane_seq - 1,
            acked_order: self.last_order,
            backpressure: false,
        };
        (accepted, ack)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ButtonPointer, Buttons, Key, Wheel};
    use rdx_input::{KeyTransition, PhysicalKey};

    fn ptr(x: u16, y: u16, bits: u8) -> Media {
        Media::ButtonPointer(ButtonPointer {
            x,
            y,
            buttons: Buttons::new(bits).unwrap(),
        })
    }

    fn key_a(transition: KeyTransition) -> Media {
        Media::Key(Key {
            key: PhysicalKey::new(0x04).unwrap(),
            transition,
        })
    }

    /// Pure pointer moves coalesce into `Latest` with +4/+16 ms tail repeats, while button edges,
    /// keys, and wheel actions piggyback as `Reliable` up to 16 unacked with cumulative `InputAck`,
    /// jitter-aware RTO (`max(srtt + 4*rtt_var, 1.5*srtt)`), and stall drain for stream fallback.
    #[test]
    fn coalesces_latest_moves_piggybacks_reliable_actions_and_drains_on_stall() {
        let mut sender = InputSender::default();
        let mut receiver = InputReceiver::default();

        // First pointer establishes button state reliably (order 1, lane_seq 1).
        let body = sender
            .send(0, ptr(10, 20, 0), Some(20_000))
            .unwrap()
            .unwrap();
        let items = decode_input_body(&body).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(
            (items[0].class, items[0].order, items[0].lane_seq),
            (InputClass::Reliable, 1, 1)
        );
        let (delivered, ack) = receiver.process(items);
        assert_eq!(delivered, [ptr(10, 20, 0)]);
        assert_eq!((ack.acked_lane_seq, ack.acked_order), (1, 1));
        sender.on_ack(10_000, ack, Some(20_000));

        // Subsequent moves with unchanged buttons classify as Latest, coalesced within 2 ms, with +4/+16 ms repeats.
        let body = sender
            .send(20_000, ptr(30, 40, 0), Some(20_000))
            .unwrap()
            .unwrap();
        let items = decode_input_body(&body).unwrap();
        assert_eq!(
            (items[0].class, items[0].order, items[0].lane_seq),
            (InputClass::Latest, 2, 0)
        );
        assert!(sender
            .send(20_500, ptr(35, 45, 0), Some(20_000))
            .unwrap()
            .is_none());
        let timer_out = sender.on_timer(22_000, Some(20_000));
        let items = decode_input_body(&timer_out.body.unwrap()).unwrap();
        assert_eq!(items[0].media, ptr(35, 45, 0), "coalesced newest move");
        // Proactive +4 ms repeat fires before ack.
        let repeat1 = sender.on_timer(24_500, Some(20_000));
        assert!(repeat1.body.is_some());
        // Acking order 3 stops remaining +16 ms repeat.
        let (_, ack) = receiver.process(items);
        sender.on_ack(25_000, ack, Some(20_000));
        assert!(sender.on_timer(40_000, Some(20_000)).body.is_none());

        // Button press + key down + wheel piggyback together; with first ACK sample = 10 ms
        // (`rtt_var = 5 ms`) and `srtt = 20 ms`, jitter-aware RTO is `max(20 + 4*5, 30) = 40 ms`.
        let b1 = sender
            .send(50_000, ptr(35, 45, 1), Some(20_000))
            .unwrap()
            .unwrap();
        let b2 = sender
            .send(51_000, key_a(KeyTransition::Down), Some(20_000))
            .unwrap()
            .unwrap();
        let b3 = sender
            .send(
                52_000,
                Media::Wheel(Wheel::new(0, 40).unwrap()),
                Some(20_000),
            )
            .unwrap()
            .unwrap();
        assert_eq!(decode_input_body(&b1).unwrap().len(), 1);
        assert_eq!(decode_input_body(&b2).unwrap().len(), 2);
        let all_three = decode_input_body(&b3).unwrap();
        assert_eq!(all_three.len(), 3);
        // Simulate losing b1/b2; receiving b3 delivers all 3 in order without HOL drop.
        let (delivered, ack) = receiver.process(all_three);
        assert_eq!(delivered.len(), 3);
        assert_eq!(ack.acked_lane_seq, 4);
        // Retransmit deadline was 50_000 + 40_000 = 90_000.
        assert_eq!(sender.next_deadline(Some(20_000)), Some(90_000));
        sender.on_ack(60_000, ack, Some(20_000));
        assert_eq!(sender.next_deadline(Some(20_000)), None);

        // Unacked reliable item stalls after INPUT_STALL_MIN_US and drains for stream fallback.
        sender
            .send(100_000, key_a(KeyTransition::Up), Some(20_000))
            .unwrap()
            .unwrap();
        let stalled = sender.on_timer(100_000 + INPUT_STALL_MIN_US, Some(20_000));
        assert_eq!(stalled.fallback, [key_a(KeyTransition::Up)]);
        assert!(!sender.is_ready());
        assert!(sender
            .send(2_000_000, key_a(KeyTransition::Down), Some(20_000))
            .is_err());
    }

    #[test]
    fn mislabeled_reliable_item_as_latest_is_rejected_by_decoder() {
        let key_bytes = encode(&key_a(KeyTransition::Down)).unwrap();
        let mut body = vec![INPUT_VERSION, 1];
        push_item(&mut body, InputClass::Latest, 1, 0, &key_bytes);
        assert!(decode_input_body(&body).is_none());
    }

    /// M21: when `retransmit_at` fires after a pointer `repeats` entry also elapsed, `on_timer`
    /// prunes expired `repeats` so `next_deadline` advances past `now` without a 0 ms duplicate send.
    #[test]
    fn retransmit_timer_prunes_expired_pointer_repeats_avoiding_zero_delay_wake() {
        let mut sender = InputSender::default();
        let mut receiver = InputReceiver::default();

        // Establish pointer buttons reliably and ack so subsequent move is Latest.
        let init = sender.send(0, ptr(10, 20, 0), None).unwrap().unwrap();
        let (_, ack) = receiver.process(decode_input_body(&init).unwrap());
        sender.on_ack(1_000, ack, None);

        // Latest pointer move at 10 ms schedules repeats at [14 ms, 26 ms].
        assert!(sender.send(10_000, ptr(30, 40, 0), None).unwrap().is_some());
        // Reliable key press at 11 ms schedules retransmit_at at 14 ms (min 3 ms).
        assert!(sender
            .send(11_000, key_a(KeyTransition::Down), None)
            .unwrap()
            .is_some());

        // Timer fires late at 15 ms (both retransmit_at=14 ms and repeats[0]=14 ms elapsed).
        let out = sender.on_timer(15_000, None);
        assert!(out.body.is_some());
        assert!(
            sender.next_deadline(None).is_some_and(|at| at > 15_000),
            "expired repeat must be pruned so next_deadline > now"
        );
        assert!(
            sender.on_timer(15_000, None).body.is_none(),
            "no immediate duplicate INPUT at same timestamp"
        );
    }

    /// Item #1: saturating the 16-item reliable window suppresses redundant 16-item resends,
    /// coalesces compatible waiting `Motion`/`Wheel` deltas pre-sequence without breaking
    /// `lane_seq` contiguity, strictly breaks on button/key/direction-reversal/cap boundaries,
    /// preserves the hard `INPUT_WAITING = 64` cap, and exports accurate `InputPressure`.
    #[test]
    fn saturated_window_skips_resend_coalesces_waiting_deltas_with_strict_boundaries_and_cap() {
        let mut sender = InputSender::default();
        let mut receiver = InputReceiver::default();
        let motion = |dx: i16, dy: i16, bits: u8| {
            Media::Motion(Motion::new(dx, dy, Buttons::new(bits).unwrap()).unwrap())
        };
        let wheel = |dx: i16, dy: i16| Media::Wheel(Wheel::new(dx, dy).unwrap());

        // Fill active 16-item reliable window (first establishes buttons=0, then 15 keys).
        let mut last_body = sender
            .send(0, ptr(10, 10, 0), Some(40_000))
            .unwrap()
            .unwrap();
        for i in 1..INPUT_OUTSTANDING {
            let key = Media::Key(Key {
                key: PhysicalKey::new(0x04 + (i as u16 % 10)).unwrap(),
                transition: if i % 2 == 1 {
                    KeyTransition::Down
                } else {
                    KeyTransition::Up
                },
            });
            last_body = sender
                .send(i as u64 * 1_000, key, Some(40_000))
                .unwrap()
                .expect("items inside active window emit immediately");
        }
        assert_eq!(
            sender.pressure(Some(40_000)),
            InputPressure {
                reliable_in_flight: 16,
                reliable_waiting: 0,
                srtt_us: 40_000,
                outstanding_cap: 16,
            }
        );

        // Window is now saturated: pushing waiting items must return Ok(None) (no redundant 16-item resend).
        // 1) Two compatible Motion deltas with buttons=0 coalesce into one waiting slot: (5, 2) + (7, 3) = (12, 5).
        assert!(sender
            .send(20_000, motion(5, 2, 0), Some(40_000))
            .unwrap()
            .is_none());
        assert!(sender
            .send(21_000, motion(7, 3, 0), Some(40_000))
            .unwrap()
            .is_none());
        assert_eq!(sender.pressure(Some(40_000)).reliable_waiting, 1);

        // 2) Direction reversal on X breaks coalescing into a second waiting slot.
        assert!(sender
            .send(22_000, motion(-4, 1, 0), Some(40_000))
            .unwrap()
            .is_none());
        assert_eq!(sender.pressure(Some(40_000)).reliable_waiting, 2);

        // 3) Button press Motion (0 -> 1) is a button-edge boundary: must NOT merge with prior OR next Motion!
        assert!(sender
            .send(23_000, motion(0, 0, 1), Some(40_000))
            .unwrap()
            .is_none());
        assert!(sender
            .send(24_000, motion(6, 0, 1), Some(40_000))
            .unwrap()
            .is_none());
        assert!(sender
            .send(25_000, motion(4, 0, 1), Some(40_000))
            .unwrap()
            .is_none());
        // Slots so far: [Motion(12,5,0), Motion(-4,1,0), Motion(0,0,1), Motion(10,0,1)] = 4 slots.
        assert_eq!(sender.pressure(Some(40_000)).reliable_waiting, 4);

        // 4) Wheel deltas coalesce, break on Key (modifier boundary), and break on direction reversal.
        assert!(sender
            .send(26_000, wheel(0, 40), Some(40_000))
            .unwrap()
            .is_none());
        assert!(sender
            .send(27_000, wheel(0, 80), Some(40_000))
            .unwrap()
            .is_none());
        assert!(sender
            .send(28_000, key_a(KeyTransition::Down), Some(40_000))
            .unwrap()
            .is_none());
        assert!(sender
            .send(29_000, wheel(0, 40), Some(40_000))
            .unwrap()
            .is_none());
        assert!(sender
            .send(30_000, wheel(0, -40), Some(40_000))
            .unwrap()
            .is_none());
        // +4 slots: [Wheel(0,120), KeyDown, Wheel(0,40), Wheel(0,-40)] -> total 8 waiting slots.
        assert_eq!(sender.pressure(Some(40_000)).reliable_waiting, 8);

        // 5) Latest pointer move while waiting is non-empty queues causally without redundant resend.
        assert!(sender
            .send(31_000, ptr(50, 60, 1), Some(40_000))
            .unwrap()
            .is_none());
        assert_eq!(sender.pressure(Some(40_000)).reliable_waiting, 8);

        // Ack all 16 in-flight items -> promotes all 8 waiting reliable items + Latest with strictly
        // contiguous `lane_seq` (17..=24) and strictly ascending `order`.
        let (first_batch, ack1) = receiver.process(decode_input_body(&last_body).unwrap());
        assert_eq!(first_batch.len(), INPUT_OUTSTANDING);
        let ack_out = sender.on_ack(40_000, ack1, Some(40_000));
        let promoted_body = ack_out
            .body
            .expect("promoted waiting items flush immediately");
        let promoted =
            decode_input_body(&promoted_body).expect("strict contiguous lane_seq & order");
        let (delivered, ack2) = receiver.process(promoted);
        assert_eq!(
            delivered,
            vec![
                motion(12, 5, 0),
                motion(-4, 1, 0),
                motion(0, 0, 1),
                motion(10, 0, 1),
                wheel(0, 120),
                key_a(KeyTransition::Down),
                wheel(0, 40),
                wheel(0, -40),
                ptr(50, 60, 1),
            ]
        );
        assert_eq!(ack2.acked_lane_seq, 24);

        // 6) Verify hard INPUT_WAITING = 64 cap: fill 16 active + 64 non-coalescable waiting -> 65th fails.
        sender.on_ack(50_000, ack2, Some(40_000));
        for i in 0..INPUT_OUTSTANDING {
            assert!(sender
                .send(60_000 + i as u64, key_a(KeyTransition::Down), Some(40_000))
                .unwrap()
                .is_some());
        }
        for i in 0..INPUT_WAITING {
            assert!(sender
                .send(70_000 + i as u64, key_a(KeyTransition::Up), Some(40_000))
                .unwrap()
                .is_none());
        }
        assert_eq!(
            sender.pressure(Some(40_000)).reliable_waiting,
            INPUT_WAITING as u32
        );
        assert!(!sender.is_ready());
        assert!(sender
            .send(80_000, key_a(KeyTransition::Down), Some(40_000))
            .is_err());
    }

    /// Item #9: RFC 6298 jitter-aware RTO prevents spurious 50 ms retries on loss-free >50 ms RTT
    /// links, keeps exponential backoff strictly monotonic, and fixes Karn's `input_srtt_us`
    /// starvation when RTT jumps or starts cold.
    #[test]
    fn jitter_aware_rto_avoids_spurious_high_rtt_retries_and_escapes_karns_starvation() {
        let mut sender = InputSender::default();
        let mut receiver = InputReceiver::default();

        // (a) Loss-free 120 ms RTT link: no spurious retry at 50 ms or 150 ms before ACK at 120 ms.
        let body = sender
            .send(0, key_a(KeyTransition::Down), Some(120_000))
            .unwrap()
            .unwrap();
        // Base RTO = max(120 ms, 180 ms) = 180 ms.
        assert_eq!(sender.next_deadline(Some(120_000)), Some(180_000));
        assert!(sender.on_timer(50_000, Some(120_000)).body.is_none());
        assert!(sender.on_timer(119_000, Some(120_000)).body.is_none());
        let (_, ack) = receiver.process(decode_input_body(&body).unwrap());
        let ack_out = sender.on_ack(120_000, ack, Some(120_000));
        assert_eq!(ack_out.fresh_srtt_us, Some(120_000));

        // (b) High-RTT 300 ms link: backoff is strictly monotonic (450 -> 900 -> 1000 ms, never shrinks).
        let mut high = InputSender::default();
        high.send(0, key_a(KeyTransition::Down), Some(300_000))
            .unwrap()
            .unwrap();
        assert_eq!(high.next_deadline(Some(300_000)), Some(450_000));
        let r1 = high.on_timer(450_000, Some(300_000));
        assert!(r1.body.is_some());
        assert_eq!(high.next_deadline(Some(300_000)), Some(450_000 + 900_000));
        let r2 = high.on_timer(1_350_000, Some(300_000));
        assert!(r2.body.is_some());
        assert_eq!(
            high.next_deadline(Some(300_000)),
            Some(1_350_000 + INPUT_RETX_BACKOFF_MAX_US)
        );

        // (c) Karn's starvation fix: cold start (`srtt = None`) on a real 100 ms RTT link.
        // Item 1 starts at 3 ms and backs off to 96 ms by t = 100 ms; its ambiguous ACK must
        // preserve the backed-off interval (not reset to 3 ms!), so Item 2 backs off once more to
        // 192 ms and Item 3 completes cleanly with zero retries, seeding `input_srtt_us = 100 ms`.
        let mut cold = InputSender::default();
        let mut cold_rx = InputReceiver::default();
        let mut captured_srtt = None;
        for round in 0..3u64 {
            let sent_at = round * 100_000;
            let transition = if round % 2 == 0 {
                KeyTransition::Down
            } else {
                KeyTransition::Up
            };
            let body = cold
                .send(sent_at, key_a(transition), None)
                .unwrap()
                .unwrap();
            let (_, ack) = cold_rx.process(decode_input_body(&body).unwrap());
            let ack_at = sent_at + 100_000;
            while let Some(due) = cold.next_deadline(None) {
                if due >= ack_at {
                    break;
                }
                let _ = cold.on_timer(due, None);
            }
            let out = cold.on_ack(ack_at, ack, None);
            if let Some(srtt) = out.fresh_srtt_us {
                captured_srtt = Some(srtt);
                break;
            }
        }
        assert_eq!(
            captured_srtt,
            Some(100_000),
            "Karn's rule must retain backed-off RTO across ambiguous ACKs and escape starvation"
        );
    }
}
