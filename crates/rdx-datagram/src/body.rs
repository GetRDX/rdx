//! The bodies both protocols carry as they are: PING and PONG (docs/direct.md §5.8), FEEDBACK (§5.11) and RECOVER
//! (§5.12). Which direction each travels is the protocol's table.

pub const FEEDBACK_BODY: usize = 64;
pub const RECOVER_BODY: usize = 12;

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

fn i64_at(bytes: &[u8], at: usize) -> i64 {
    i64::from_be_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

fn is_zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|byte| *byte == 0)
}

/// PING body: the sender's clock and a sequence number; the rest of the packet is padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ping {
    pub t1: i64,
    pub seq: u32,
}

impl Ping {
    pub fn encode(&self) -> [u8; 12] {
        let mut out = [0u8; 12];
        out[..8].copy_from_slice(&self.t1.to_be_bytes());
        out[8..12].copy_from_slice(&self.seq.to_be_bytes());
        out
    }

    pub fn decode(body: &[u8]) -> Option<Self> {
        (body.len() >= 12).then(|| Self {
            t1: i64_at(body, 0),
            seq: u32_at(body, 8),
        })
    }
}

/// PONG body: the PING's fields echoed, the answerer's receive and send times and the highest frame whose sending
/// ended; the rest of the packet is padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pong {
    pub t1: i64,
    pub seq: u32,
    pub t2: i64,
    pub t3: i64,
    pub last_sent_frame_id: u32,
}

impl Pong {
    pub fn encode(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out[..8].copy_from_slice(&self.t1.to_be_bytes());
        out[8..12].copy_from_slice(&self.seq.to_be_bytes());
        out[12..20].copy_from_slice(&self.t2.to_be_bytes());
        out[20..28].copy_from_slice(&self.t3.to_be_bytes());
        out[28..32].copy_from_slice(&self.last_sent_frame_id.to_be_bytes());
        out
    }

    pub fn decode(body: &[u8]) -> Option<Self> {
        (body.len() >= 32).then(|| Self {
            t1: i64_at(body, 0),
            seq: u32_at(body, 8),
            t2: i64_at(body, 12),
            t3: i64_at(body, 20),
            last_sent_frame_id: u32_at(body, 28),
        })
    }
}

/// Cumulative ECN markings echoed by a Direct v2 receiver when both ends settled `ecn`
/// (RFC 9331 L4S). Carried in bytes `46..48` (`ect1`, big-endian) and `61..63` (`ce`, big-endian)
/// of the 64-byte [`Feedback`] body while keeping byte `63 == 0`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EcnFeedback {
    pub ect1: u16,
    pub ce: u16,
}

/// FEEDBACK body (§5.11): the receiver's cumulative counts, its newest one-way delay and spread samples, its round
/// trip and whether it presents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Feedback {
    pub last_complete_frame_id: u32,
    pub highest_seen_frame_id: u32,
    pub host_sent_frame_id: u32,
    pub frames_complete: u32,
    pub frames_recovered: u32,
    pub loss_events: u32,
    pub shards_received: u32,
    pub shards_expected: u32,
    pub owd_frame_id: u32,
    pub owd_us: i32,
    pub sample_frame_id: u32,
    pub sample_shards: u16,
    pub sample_recv_spread_us: u32,
    pub sample_send_spread_us: u32,
    pub srtt_us: u32,
    pub presenting: bool,
}

impl Feedback {
    pub fn encode(&self) -> [u8; FEEDBACK_BODY] {
        let mut out = [0u8; FEEDBACK_BODY];
        let words = [
            self.last_complete_frame_id,
            self.highest_seen_frame_id,
            self.host_sent_frame_id,
            self.frames_complete,
            self.frames_recovered,
            self.loss_events,
            self.shards_received,
            self.shards_expected,
            self.owd_frame_id,
            self.owd_us as u32,
            self.sample_frame_id,
        ];
        for (index, word) in words.iter().enumerate() {
            out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out[44..46].copy_from_slice(&self.sample_shards.to_be_bytes());
        out[48..52].copy_from_slice(&self.sample_recv_spread_us.to_be_bytes());
        out[52..56].copy_from_slice(&self.sample_send_spread_us.to_be_bytes());
        out[56..60].copy_from_slice(&self.srtt_us.to_be_bytes());
        out[60] = u8::from(self.presenting);
        out
    }

    pub fn decode(body: &[u8]) -> Option<Self> {
        if body.len() != FEEDBACK_BODY
            || !is_zero(&body[46..48])
            || body[60] > 1
            || !is_zero(&body[61..64])
        {
            return None;
        }
        Some(Self {
            last_complete_frame_id: u32_at(body, 0),
            highest_seen_frame_id: u32_at(body, 4),
            host_sent_frame_id: u32_at(body, 8),
            frames_complete: u32_at(body, 12),
            frames_recovered: u32_at(body, 16),
            loss_events: u32_at(body, 20),
            shards_received: u32_at(body, 24),
            shards_expected: u32_at(body, 28),
            owd_frame_id: u32_at(body, 32),
            owd_us: u32_at(body, 36) as i32,
            sample_frame_id: u32_at(body, 40),
            sample_shards: u16_at(body, 44),
            sample_recv_spread_us: u32_at(body, 48),
            sample_send_spread_us: u32_at(body, 52),
            srtt_us: u32_at(body, 56),
            presenting: body[60] == 1,
        })
    }

    /// Encodes FEEDBACK, optionally carrying Direct v2 ECN counters in reserved bytes `46..48`
    /// (`ect1` BE) and `61..63` (`ce` BE) while keeping byte `63 == 0`. `None` produces the
    /// exact bytes of [`Self::encode`].
    pub fn encode_with_ecn(&self, ecn: Option<EcnFeedback>) -> [u8; FEEDBACK_BODY] {
        let mut out = self.encode();
        if let Some(ecn) = ecn {
            out[46..48].copy_from_slice(&ecn.ect1.to_be_bytes());
            out[61..63].copy_from_slice(&ecn.ce.to_be_bytes());
        }
        out
    }

    /// Decodes FEEDBACK, accepting ECN counters in bytes `46..48` and `61..63` only when
    /// `allow_ecn` is true (and always requiring byte `63 == 0`). When `!allow_ecn`, requires
    /// `46..48` and `61..64` to be zero, matching [`Self::decode`].
    pub fn decode_with_ecn(body: &[u8], allow_ecn: bool) -> Option<(Self, EcnFeedback)> {
        if body.len() != FEEDBACK_BODY || body[60] > 1 || body[63] != 0 {
            return None;
        }
        if !allow_ecn && (!is_zero(&body[46..48]) || !is_zero(&body[61..63])) {
            return None;
        }
        let feedback = Self {
            last_complete_frame_id: u32_at(body, 0),
            highest_seen_frame_id: u32_at(body, 4),
            host_sent_frame_id: u32_at(body, 8),
            frames_complete: u32_at(body, 12),
            frames_recovered: u32_at(body, 16),
            loss_events: u32_at(body, 20),
            shards_received: u32_at(body, 24),
            shards_expected: u32_at(body, 28),
            owd_frame_id: u32_at(body, 32),
            owd_us: u32_at(body, 36) as i32,
            sample_frame_id: u32_at(body, 40),
            sample_shards: u16_at(body, 44),
            sample_recv_spread_us: u32_at(body, 48),
            sample_send_spread_us: u32_at(body, 52),
            srtt_us: u32_at(body, 56),
            presenting: body[60] == 1,
        };
        let ecn = if allow_ecn {
            EcnFeedback {
                ect1: u16_at(body, 46),
                ce: u16_at(body, 61),
            }
        } else {
            EcnFeedback::default()
        };
        Some((feedback, ecn))
    }
}

/// RECOVER reasons (§5.12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RecoverReason {
    FrameLost = 1,
    FrameGap = 2,
    DecodeError = 3,
    DecodeBacklog = 4,
    StreamError = 5,
}

impl RecoverReason {
    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::FrameLost,
            2 => Self::FrameGap,
            3 => Self::DecodeError,
            4 => Self::DecodeBacklog,
            5 => Self::StreamError,
            _ => return None,
        })
    }
}

/// RECOVER body (§5.12): the receiver asks for a key frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recover {
    pub last_good_frame_id: u32,
    pub lost_frame_id: u32,
    pub reason: RecoverReason,
}

impl Recover {
    pub fn encode(&self) -> [u8; RECOVER_BODY] {
        let mut out = [0u8; RECOVER_BODY];
        out[..4].copy_from_slice(&self.last_good_frame_id.to_be_bytes());
        out[4..8].copy_from_slice(&self.lost_frame_id.to_be_bytes());
        out[8] = self.reason as u8;
        out
    }

    pub fn decode(body: &[u8]) -> Option<Self> {
        if body.len() != RECOVER_BODY || !is_zero(&body[9..12]) {
            return None;
        }
        Some(Self {
            last_good_frame_id: u32_at(body, 0),
            lost_frame_id: u32_at(body, 4),
            reason: RecoverReason::from_code(body[8])?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_round_trip() {
        let ping = Ping { t1: 99, seq: 3 };
        assert_eq!(Ping::decode(&ping.encode()), Some(ping));
        let pong = Pong {
            t1: 1,
            seq: 2,
            t2: 3,
            t3: 4,
            last_sent_frame_id: 5,
        };
        assert_eq!(
            Pong::decode(&[pong.encode().as_slice(), &[0; 8]].concat()),
            Some(pong)
        );
        let feedback = Feedback {
            last_complete_frame_id: 1,
            highest_seen_frame_id: 2,
            host_sent_frame_id: 3,
            frames_complete: 4,
            frames_recovered: 5,
            loss_events: 6,
            shards_received: 7,
            shards_expected: 8,
            owd_frame_id: 9,
            owd_us: -10,
            sample_frame_id: 11,
            sample_shards: 12,
            sample_recv_spread_us: 13,
            sample_send_spread_us: 14,
            srtt_us: 15,
            presenting: true,
        };
        let encoded = feedback.encode();
        assert_eq!(encoded[60], 1);
        assert_eq!(Feedback::decode(&encoded), Some(feedback));
        let mut bad = encoded;
        bad[62] = 1;
        assert_eq!(Feedback::decode(&bad), None);
        let recover = Recover {
            last_good_frame_id: 4,
            lost_frame_id: 5,
            reason: RecoverReason::DecodeBacklog,
        };
        assert_eq!(Recover::decode(&recover.encode()), Some(recover));
    }

    #[test]
    fn feedback_ecn_wire_layout_round_trips_and_legacy_rejects_nonzero() {
        let feedback = Feedback {
            last_complete_frame_id: 10,
            highest_seen_frame_id: 11,
            sample_shards: 32,
            srtt_us: 15_000,
            presenting: true,
            ..Feedback::default()
        };
        let ecn = EcnFeedback {
            ect1: 0x1234,
            ce: 0x5678,
        };
        assert_eq!(feedback.encode_with_ecn(None), feedback.encode());
        let encoded = feedback.encode_with_ecn(Some(ecn));
        assert_eq!(encoded.len(), FEEDBACK_BODY);
        assert_eq!(&encoded[46..48], &[0x12, 0x34]);
        assert_eq!(&encoded[61..63], &[0x56, 0x78]);
        assert_eq!(encoded[63], 0);
        assert_eq!(
            Feedback::decode_with_ecn(&encoded, true),
            Some((feedback, ecn))
        );
        assert_eq!(
            Feedback::decode_with_ecn(&encoded, false),
            None,
            "non-ECN peer must reject non-zero ECN bytes"
        );
        assert_eq!(
            Feedback::decode(&encoded),
            None,
            "legacy decode() stays unchanged and rejects non-zero ECN bytes"
        );
        assert_eq!(
            Feedback::decode_with_ecn(&feedback.encode(), false),
            Some((feedback, EcnFeedback::default()))
        );
        let mut trailing_nonzero = encoded;
        trailing_nonzero[63] = 1;
        assert_eq!(
            Feedback::decode_with_ecn(&trailing_nonzero, true),
            None,
            "byte 63 remains reserved and must be zero"
        );
    }
}
