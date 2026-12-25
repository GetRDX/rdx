//! AUDIO_STATE on the `control` signal of a `direct` session
//! (`docs/superpowers/specs/2026-10-07-direct-audio-design.md`, §5.6): host to viewer, kind
//! 0x89, exactly [`AUDIO_STATE_LEN`] bytes, only in a session that settled the feature
//! `audio`.
//!
//! | Offset | Size | Field |
//! | --- | --- | --- |
//! | 0 | 4 | `RDXI` |
//! | 4 | 1 | 0x01 |
//! | 5 | 1 | 0x89 |
//! | 6 | 1 | state: 0 sending, 1 off by the host's setting, 2 paused by the host for the connection |
//! | 7 | 1 | reserved, 0 |
//!
//! The host sends it at each change of state and only then. Any other state value, a
//! reserved byte that is not zero, or another length is [`Malformed`], which ends the
//! session as step 1's rule for control kinds does.

pub const KIND_AUDIO_STATE: u8 = 0x89;
pub const AUDIO_STATE_LEN: usize = 8;

// Kinds from 0x81 flow from the host; quality's QUALITY_STATE is the kind before.
const _: () = assert!(KIND_AUDIO_STATE > 0x80);
const _: () = assert!(KIND_AUDIO_STATE == crate::quality::KIND_QUALITY_STATE + 1);

/// The message is not an AUDIO_STATE this version accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed;

/// What the host does with the session's sound, byte 6.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostAudioState {
    /// 0: sound is sent while there is any.
    Sending,
    /// 1: the host's audio setting is off ("The host has turned sound sharing off.").
    Off,
    /// 2: the host's quality policy paused it ("Sound is paused for a slow connection.").
    Paused,
}

/// `RDXI`, wire version 1 and the kind: bytes 0-5.
const HEADER: [u8; 6] = [b'R', b'D', b'X', b'I', 0x01, KIND_AUDIO_STATE];
const STATE_AT: usize = 6;

const _: () = assert!(STATE_AT + 2 == AUDIO_STATE_LEN);

impl HostAudioState {
    fn wire(self) -> u8 {
        match self {
            Self::Sending => 0,
            Self::Off => 1,
            Self::Paused => 2,
        }
    }

    fn from_wire(number: u8) -> Result<Self, Malformed> {
        match number {
            0 => Ok(Self::Sending),
            1 => Ok(Self::Off),
            2 => Ok(Self::Paused),
            _ => Err(Malformed),
        }
    }
}

/// The AUDIO_STATE that says `state`. Every state has one, so this never fails.
pub fn encode_state(state: HostAudioState) -> Result<[u8; AUDIO_STATE_LEN], Malformed> {
    let mut bytes = [0; AUDIO_STATE_LEN];
    bytes[..STATE_AT].copy_from_slice(&HEADER);
    bytes[STATE_AT] = state.wire();
    Ok(bytes)
}

/// An AUDIO_STATE as received, or [`Malformed`]: another length, header or kind, a state
/// other than 0 to 2, or a reserved byte that is not zero.
pub fn decode_state(bytes: &[u8]) -> Result<HostAudioState, Malformed> {
    let bytes: &[u8; AUDIO_STATE_LEN] = bytes.try_into().map_err(|_| Malformed)?;
    let [.., state, reserved] = *bytes;
    if bytes[..STATE_AT] != HEADER || reserved != 0 {
        return Err(Malformed);
    }
    HostAudioState::from_wire(state)
}

#[cfg(test)]
mod tests;
