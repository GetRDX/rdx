//! MIC_REQUEST (0x49, viewer -> host) and MIC_STATE (0x8d, host -> viewer) on the `control`
//! signal of a `direct` session that settled `microphone`.
//!
//! Both messages are 8 bytes: `RDXI`, wire version `0x01`, kind byte, state byte, flags byte.
//! Any unknown state, nonzero reserved flag bit, bad header/kind, or wrong length is [`Malformed`].

pub const KIND_MIC_REQUEST: u8 = 0x49;
pub const MIC_REQUEST_LEN: usize = 8;

pub const KIND_MIC_STATE: u8 = 0x8d;
pub const MIC_STATE_LEN: usize = 8;

const _: () = assert!(KIND_MIC_REQUEST < 0x80);
const _: () = assert!(KIND_MIC_STATE > 0x80);
const _: () = assert!(KIND_MIC_REQUEST == crate::app_window::KIND_APP_WINDOW_SIZE + 1);
const _: () = assert!(KIND_MIC_STATE == crate::app_window::KIND_APP_ICON + 1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum MicRequestState {
    #[default]
    Off = 0,
    Active = 1,
    PushToTalk = 2,
}

impl MicRequestState {
    pub const fn wire(self) -> u8 {
        self as u8
    }

    pub const fn from_wire(value: u8) -> Result<Self, Malformed> {
        match value {
            0 => Ok(Self::Off),
            1 => Ok(Self::Active),
            2 => Ok(Self::PushToTalk),
            _ => Err(Malformed),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MicRequestFlags {
    pub prefer_10ms: bool,
    pub viewer_aec_active: bool,
}

impl MicRequestFlags {
    pub const PREFER_10MS: u8 = 0x01;
    pub const VIEWER_AEC_ACTIVE: u8 = 0x02;
    const KNOWN_MASK: u8 = Self::PREFER_10MS | Self::VIEWER_AEC_ACTIVE;

    pub const fn bits(self) -> u8 {
        (if self.prefer_10ms {
            Self::PREFER_10MS
        } else {
            0
        }) | (if self.viewer_aec_active {
            Self::VIEWER_AEC_ACTIVE
        } else {
            0
        })
    }

    pub const fn from_bits(bits: u8) -> Result<Self, Malformed> {
        if bits & !Self::KNOWN_MASK != 0 {
            return Err(Malformed);
        }
        Ok(Self {
            prefer_10ms: bits & Self::PREFER_10MS != 0,
            viewer_aec_active: bits & Self::VIEWER_AEC_ACTIVE != 0,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MicRequest {
    pub state: MicRequestState,
    pub flags: MicRequestFlags,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum MicHostState {
    #[default]
    Ready = 0,
    Active = 1,
    HostOff = 2,
    DriverMissing = 3,
    DriverError = 4,
    Paused = 5,
    Disallowed = 6,
}

impl MicHostState {
    pub const fn wire(self) -> u8 {
        self as u8
    }

    pub const fn from_wire(value: u8) -> Result<Self, Malformed> {
        match value {
            0 => Ok(Self::Ready),
            1 => Ok(Self::Active),
            2 => Ok(Self::HostOff),
            3 => Ok(Self::DriverMissing),
            4 => Ok(Self::DriverError),
            5 => Ok(Self::Paused),
            6 => Ok(Self::Disallowed),
            _ => Err(Malformed),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MicStateFlags {
    pub accepts_10ms: bool,
}

impl MicStateFlags {
    pub const ACCEPTS_10MS: u8 = 0x01;
    const KNOWN_MASK: u8 = Self::ACCEPTS_10MS;

    pub const fn bits(self) -> u8 {
        if self.accepts_10ms {
            Self::ACCEPTS_10MS
        } else {
            0
        }
    }

    pub const fn from_bits(bits: u8) -> Result<Self, Malformed> {
        if bits & !Self::KNOWN_MASK != 0 {
            return Err(Malformed);
        }
        Ok(Self {
            accepts_10ms: bits & Self::ACCEPTS_10MS != 0,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MicState {
    pub state: MicHostState,
    pub flags: MicStateFlags,
}

const REQUEST_HEADER: [u8; 6] = [b'R', b'D', b'X', b'I', 0x01, KIND_MIC_REQUEST];
const STATE_HEADER: [u8; 6] = [b'R', b'D', b'X', b'I', 0x01, KIND_MIC_STATE];

pub fn encode_request(request: MicRequest) -> Result<[u8; MIC_REQUEST_LEN], Malformed> {
    let mut bytes = [0u8; MIC_REQUEST_LEN];
    bytes[..6].copy_from_slice(&REQUEST_HEADER);
    bytes[6] = request.state.wire();
    bytes[7] = request.flags.bits();
    Ok(bytes)
}

pub fn decode_request(bytes: &[u8]) -> Result<MicRequest, Malformed> {
    let bytes: &[u8; MIC_REQUEST_LEN] = bytes.try_into().map_err(|_| Malformed)?;
    if bytes[..6] != REQUEST_HEADER {
        return Err(Malformed);
    }
    Ok(MicRequest {
        state: MicRequestState::from_wire(bytes[6])?,
        flags: MicRequestFlags::from_bits(bytes[7])?,
    })
}

pub fn encode_state(state: MicState) -> Result<[u8; MIC_STATE_LEN], Malformed> {
    let mut bytes = [0u8; MIC_STATE_LEN];
    bytes[..6].copy_from_slice(&STATE_HEADER);
    bytes[6] = state.state.wire();
    bytes[7] = state.flags.bits();
    Ok(bytes)
}

pub fn decode_state(bytes: &[u8]) -> Result<MicState, Malformed> {
    let bytes: &[u8; MIC_STATE_LEN] = bytes.try_into().map_err(|_| Malformed)?;
    if bytes[..6] != STATE_HEADER {
        return Err(Malformed);
    }
    Ok(MicState {
        state: MicHostState::from_wire(bytes[6])?,
        flags: MicStateFlags::from_bits(bytes[7])?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mic_request_layout_and_fail_closed_validation() {
        let valid_states = [
            (MicRequestState::Off, 0u8),
            (MicRequestState::Active, 1),
            (MicRequestState::PushToTalk, 2),
        ];
        for (state, code) in valid_states {
            for flags_byte in 0..=3u8 {
                let flags = MicRequestFlags::from_bits(flags_byte).unwrap();
                let req = MicRequest { state, flags };
                let expected = [b'R', b'D', b'X', b'I', 0x01, 0x49, code, flags_byte];
                assert_eq!(encode_request(req), Ok(expected));
                assert_eq!(decode_request(&expected), Ok(req));
            }
        }

        let base = *b"RDXI\x01\x49\x01\x03";
        let admitted = |b: &[u8]| {
            b.len() == MIC_REQUEST_LEN
                && b[..6] == *b"RDXI\x01\x49"
                && b[6] <= 2
                && (b[7] & !0x03) == 0
        };
        for at in 0..MIC_REQUEST_LEN {
            for value in 0..=u8::MAX {
                let mut bytes = base;
                bytes[at] = value;
                let decoded = decode_request(&bytes);
                assert_eq!(
                    decoded.is_ok(),
                    admitted(&bytes),
                    "byte {at} = {value:#04x}"
                );
                if let Ok(req) = decoded {
                    assert_eq!(encode_request(req), Ok(bytes));
                }
            }
        }
        for len in (0..=32).filter(|&l| l != MIC_REQUEST_LEN) {
            let mut bytes = base.to_vec();
            bytes.resize(len, 0);
            assert_eq!(decode_request(&bytes), Err(Malformed), "length {len}");
        }
    }

    #[test]
    fn mic_state_layout_and_fail_closed_validation() {
        let valid_states = [
            (MicHostState::Ready, 0u8),
            (MicHostState::Active, 1),
            (MicHostState::HostOff, 2),
            (MicHostState::DriverMissing, 3),
            (MicHostState::DriverError, 4),
            (MicHostState::Paused, 5),
            (MicHostState::Disallowed, 6),
        ];
        for (state, code) in valid_states {
            for flags_byte in 0..=1u8 {
                let flags = MicStateFlags::from_bits(flags_byte).unwrap();
                let msg = MicState { state, flags };
                let expected = [b'R', b'D', b'X', b'I', 0x01, 0x8d, code, flags_byte];
                assert_eq!(encode_state(msg), Ok(expected));
                assert_eq!(decode_state(&expected), Ok(msg));
            }
        }

        let base = *b"RDXI\x01\x8d\x03\x01";
        let admitted = |b: &[u8]| {
            b.len() == MIC_STATE_LEN
                && b[..6] == *b"RDXI\x01\x8d"
                && b[6] <= 6
                && (b[7] & !0x01) == 0
        };
        for at in 0..MIC_STATE_LEN {
            for value in 0..=u8::MAX {
                let mut bytes = base;
                bytes[at] = value;
                let decoded = decode_state(&bytes);
                assert_eq!(
                    decoded.is_ok(),
                    admitted(&bytes),
                    "byte {at} = {value:#04x}"
                );
                if let Ok(st) = decoded {
                    assert_eq!(encode_state(st), Ok(bytes));
                }
            }
        }
        for len in (0..=32).filter(|&l| l != MIC_STATE_LEN) {
            let mut bytes = base.to_vec();
            bytes.resize(len, 0);
            assert_eq!(decode_state(&bytes), Err(Malformed), "length {len}");
        }
    }
}
