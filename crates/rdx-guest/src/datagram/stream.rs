//! The datagram lane's messages in the Noise stream (the lane's design, §3): HELLO and SILENT from the page, ANSWER,
//! SWITCH and OVER from the host. Each has exactly its length; any other length or field value is malformed. When
//! each may come is the reader's ([`crate::FrameReader`]) on the page and the host's [`super::HostLane`].

use crate::HandshakeError;

/// Tag 21, page to host.
pub const HELLO: u8 = 21;
/// Tag 22, host to page.
pub const ANSWER: u8 = 22;
/// Tag 23, host to page.
pub const SWITCH: u8 = 23;
/// Tag 24, page to host.
pub const SILENT: u8 = 24;
/// Tag 25, host to page.
pub const OVER: u8 = 25;

/// The lane's version in HELLO and ANSWER.
pub const VERSION: u8 = 1;
/// HELLO's carrier byte for WebTransport.
pub const CARRIER_WEBTRANSPORT: u8 = 1;
/// HELLO's carrier byte for bilateral Direct UDP P2P.
pub const CARRIER_DIRECT_UDP: u8 = 2;
/// HELLO's carrier byte for bilateral WebRTC DataChannel P2P.
pub const CARRIER_WEBRTC_DC: u8 = 3;

pub const HELLO_LEN: usize = 38;
pub const ANSWER_LEN: usize = 42;
pub const REFUSAL_LEN: usize = 4;
pub const SWITCH_LEN: usize = 8;
pub const SILENT_LEN: usize = 3;
pub const OVER_LEN: usize = 3;

/// The least datagram size either side may name (§3.1, §3.2).
pub const MIN_DATAGRAM: u16 = 1024;
/// The relay's `max`, the largest datagram the endpoint sends (§10.5).
pub const MAX_DATAGRAM: u16 = 1148;

/// DATAGRAM_HELLO (§3.1): the page's attempt number, its carrier, its largest datagram and its fresh X25519 public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hello {
    pub attempt: u8,
    pub carrier: u8,
    pub size: u16,
    pub public: [u8; 32],
}

/// Why a host refused a HELLO (§3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Refusal {
    NoLane = 1,
    Off = 2,
    Size = 3,
    NotVideo = 4,
    BadKey = 5,
    Early = 6,
}

impl Refusal {
    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::NoLane,
            2 => Self::Off,
            3 => Self::Size,
            4 => Self::NotVideo,
            5 => Self::BadKey,
            6 => Self::Early,
            _ => return None,
        })
    }

    /// Whether ending an attempt with this refusal counts as a fallback (§3.2, §9.4): `early` and `no_lane` do not.
    pub fn counts_fallback(self) -> bool {
        !matches!(self, Self::Early | Self::NoLane)
    }
}

/// DATAGRAM_ANSWER (§3.2) to the HELLO of `attempt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Accepted {
        attempt: u8,
        channel: u32,
        size: u16,
        public: [u8; 32],
    },
    Refused {
        attempt: u8,
        refusal: Refusal,
    },
}

impl Answer {
    pub fn attempt(&self) -> u8 {
        match self {
            Self::Accepted { attempt, .. } | Self::Refused { attempt, .. } => *attempt,
        }
    }
}

/// Why an attempt ended (§3.6): the one table for SWITCH to the stream, OVER, the host's record and the summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Fallback {
    Quiet = 1,
    PageQuiet = 2,
    Storm = 3,
    Carrier = 4,
    Forged = 5,
    Damaged = 6,
    Probe = 7,
    Host = 8,
}

impl Fallback {
    pub const ALL: [Self; 8] = [
        Self::Quiet,
        Self::PageQuiet,
        Self::Storm,
        Self::Carrier,
        Self::Forged,
        Self::Damaged,
        Self::Probe,
        Self::Host,
    ];

    pub fn from_code(code: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| *reason as u8 == code)
    }
}

/// Where video goes from a SWITCH's frame on (§3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    /// To datagrams; a SWITCH there carries no reason.
    Datagrams,
    /// Back to the stream, for this reason.
    Stream(Fallback),
}

/// DATAGRAM_SWITCH (§3.3): video goes by `to` from frame `from` on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Switch {
    pub attempt: u8,
    pub to: Path,
    pub from: u32,
}

/// What the page saw that made it send SILENT (§3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Silence {
    Quiet = 1,
    Carrier = 2,
    Forged = 3,
    Damaged = 4,
    Keys = 5,
}

impl Silence {
    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::Quiet,
            2 => Self::Carrier,
            3 => Self::Forged,
            4 => Self::Damaged,
            5 => Self::Keys,
            _ => return None,
        })
    }

    /// The fallback a host records for this SILENT (§3.6).
    pub fn fallback(self) -> Fallback {
        match self {
            Self::Quiet => Fallback::PageQuiet,
            Self::Carrier => Fallback::Carrier,
            Self::Forged => Fallback::Forged,
            Self::Damaged | Self::Keys => Fallback::Damaged,
        }
    }
}

/// DATAGRAM_SILENT (§3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Silent {
    pub attempt: u8,
    pub reason: Silence,
}

/// DATAGRAM_OVER (§3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Over {
    pub attempt: u8,
    pub reason: Fallback,
}

/// A lane message a page sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FromPage {
    Hello(Hello),
    Silent(Silent),
}

/// A lane message a host sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FromHost {
    Answer(Answer),
    Switch(Switch),
    Over(Over),
}

impl Hello {
    /// A WebTransport [`Hello`] (`CARRIER_WEBTRANSPORT`).
    pub const fn new(attempt: u8, size: u16, public: [u8; 32]) -> Self {
        Self {
            attempt,
            carrier: CARRIER_WEBTRANSPORT,
            size,
            public,
        }
    }

    /// A Direct UDP P2P [`Hello`] (`CARRIER_DIRECT_UDP`).
    pub const fn direct_udp(attempt: u8, size: u16, public: [u8; 32]) -> Self {
        Self {
            attempt,
            carrier: CARRIER_DIRECT_UDP,
            size,
            public,
        }
    }

    /// A WebRTC DataChannel P2P [`Hello`] (`CARRIER_WEBRTC_DC`).
    pub const fn webrtc_dc(attempt: u8, size: u16, public: [u8; 32]) -> Self {
        Self {
            attempt,
            carrier: CARRIER_WEBRTC_DC,
            size,
            public,
        }
    }

    /// The 38 bytes of §3.1. Refused for a size under [`MIN_DATAGRAM`] or an unknown carrier.
    pub fn encode(&self) -> Result<[u8; HELLO_LEN], HandshakeError> {
        if self.size < MIN_DATAGRAM
            || !matches!(
                self.carrier,
                CARRIER_WEBTRANSPORT | CARRIER_DIRECT_UDP | CARRIER_WEBRTC_DC
            )
        {
            return Err(HandshakeError::Malformed);
        }
        let mut out = [0u8; HELLO_LEN];
        out[..4].copy_from_slice(&[HELLO, VERSION, self.attempt, self.carrier]);
        out[4..6].copy_from_slice(&self.size.to_be_bytes());
        out[6..].copy_from_slice(&self.public);
        Ok(out)
    }
}

impl Answer {
    /// 42 bytes accepted, 4 refused (§3.2). Refused for an accepted size under [`MIN_DATAGRAM`] or odd, and a
    /// channel id of 0.
    pub fn encode(&self) -> Result<Vec<u8>, HandshakeError> {
        match *self {
            Self::Accepted {
                attempt,
                channel,
                size,
                public,
            } => {
                if channel == 0 || size < MIN_DATAGRAM || size % 2 != 0 {
                    return Err(HandshakeError::Malformed);
                }
                let mut out = Vec::with_capacity(ANSWER_LEN);
                out.extend_from_slice(&[ANSWER, VERSION, attempt, 0]);
                out.extend_from_slice(&channel.to_be_bytes());
                out.extend_from_slice(&size.to_be_bytes());
                out.extend_from_slice(&public);
                Ok(out)
            }
            Self::Refused { attempt, refusal } => Ok(vec![ANSWER, VERSION, attempt, refusal as u8]),
        }
    }
}

impl Switch {
    /// The 8 bytes of §3.3. Refused for a frame of 0.
    pub fn encode(&self) -> Result<[u8; SWITCH_LEN], HandshakeError> {
        if self.from == 0 {
            return Err(HandshakeError::Malformed);
        }
        let (to, reason) = match self.to {
            Path::Datagrams => (1, 0),
            Path::Stream(reason) => (2, reason as u8),
        };
        let mut out = [0u8; SWITCH_LEN];
        out[..4].copy_from_slice(&[SWITCH, self.attempt, to, reason]);
        out[4..].copy_from_slice(&self.from.to_be_bytes());
        Ok(out)
    }
}

impl Silent {
    pub fn encode(&self) -> [u8; SILENT_LEN] {
        [SILENT, self.attempt, self.reason as u8]
    }
}

impl Over {
    pub fn encode(&self) -> [u8; OVER_LEN] {
        [OVER, self.attempt, self.reason as u8]
    }
}

impl FromHost {
    pub fn encode(&self) -> Result<Vec<u8>, HandshakeError> {
        match self {
            Self::Answer(answer) => answer.encode(),
            Self::Switch(switch) => switch.encode().map(|bytes| bytes.to_vec()),
            Self::Over(over) => Ok(over.encode().to_vec()),
        }
    }
}

impl FromPage {
    pub fn encode(&self) -> Result<Vec<u8>, HandshakeError> {
        match self {
            Self::Hello(hello) => hello.encode().map(|bytes| bytes.to_vec()),
            Self::Silent(silent) => Ok(silent.encode().to_vec()),
        }
    }
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

fn public_at(bytes: &[u8], at: usize) -> [u8; 32] {
    bytes[at..at + 32].try_into().expect("32 bytes")
}

/// HELLO or SILENT, exactly as §3.1 and §3.5 lay them out; None for a message of another tag. A HELLO of another
/// version or carrier, or of a size under [`MIN_DATAGRAM`], is malformed. Whether its attempt and a SILENT may come
/// now is [`super::HostLane`]'s.
pub(crate) fn decode_from_page(bytes: &[u8]) -> Option<Result<FromPage, HandshakeError>> {
    let malformed = || Some(Err(HandshakeError::Malformed));
    match bytes.first().copied()? {
        HELLO => {
            if bytes.len() != HELLO_LEN
                || bytes[1] != VERSION
                || !matches!(
                    bytes[3],
                    CARRIER_WEBTRANSPORT | CARRIER_DIRECT_UDP | CARRIER_WEBRTC_DC
                )
            {
                return malformed();
            }
            let size = u16::from_be_bytes([bytes[4], bytes[5]]);
            if size < MIN_DATAGRAM {
                return malformed();
            }
            Some(Ok(FromPage::Hello(Hello {
                attempt: bytes[2],
                carrier: bytes[3],
                size,
                public: public_at(bytes, 6),
            })))
        }
        SILENT => match bytes {
            [SILENT, attempt, reason] => match Silence::from_code(*reason) {
                Some(reason) => Some(Ok(FromPage::Silent(Silent {
                    attempt: *attempt,
                    reason,
                }))),
                None => malformed(),
            },
            _ => malformed(),
        },
        _ => None,
    }
}

/// ANSWER, SWITCH or OVER, exactly as §3.2-§3.4 lay them out; None for a message of another tag.
pub(crate) fn decode_from_host(bytes: &[u8]) -> Option<Result<FromHost, HandshakeError>> {
    let malformed = Some(Err(HandshakeError::Malformed));
    let message = match bytes.first().copied()? {
        ANSWER => decode_answer(bytes).map(FromHost::Answer),
        SWITCH => decode_switch(bytes).map(FromHost::Switch),
        OVER => match bytes {
            [OVER, attempt, reason] => Fallback::from_code(*reason).map(|reason| {
                FromHost::Over(Over {
                    attempt: *attempt,
                    reason,
                })
            }),
            _ => None,
        },
        _ => return None,
    };
    message.map(Ok).or(malformed)
}

fn decode_answer(bytes: &[u8]) -> Option<Answer> {
    if bytes.len() < REFUSAL_LEN || bytes[1] != VERSION {
        return None;
    }
    let attempt = bytes[2];
    match (bytes[3], bytes.len()) {
        (0, ANSWER_LEN) => {
            let channel = u32_at(bytes, 4);
            let size = u16::from_be_bytes([bytes[8], bytes[9]]);
            (channel != 0 && size >= MIN_DATAGRAM && size.is_multiple_of(2)).then(|| {
                Answer::Accepted {
                    attempt,
                    channel,
                    size,
                    public: public_at(bytes, 10),
                }
            })
        }
        (status, REFUSAL_LEN) => {
            Refusal::from_code(status).map(|refusal| Answer::Refused { attempt, refusal })
        }
        _ => None,
    }
}

fn decode_switch(bytes: &[u8]) -> Option<Switch> {
    if bytes.len() != SWITCH_LEN {
        return None;
    }
    let from = u32_at(bytes, 4);
    let to = match (bytes[2], bytes[3]) {
        (1, 0) => Path::Datagrams,
        (2, reason) => Path::Stream(Fallback::from_code(reason)?),
        _ => return None,
    };
    (from != 0).then_some(Switch {
        attempt: bytes[1],
        to,
        from,
    })
}
