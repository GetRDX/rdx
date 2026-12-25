use super::*;

/// The three states as the spec's table writes them (§5.6), byte for byte.
const STATES: [(HostAudioState, [u8; AUDIO_STATE_LEN]); 3] = [
    (HostAudioState::Sending, *b"RDXI\x01\x89\x00\x00"),
    (HostAudioState::Off, *b"RDXI\x01\x89\x01\x00"),
    (HostAudioState::Paused, *b"RDXI\x01\x89\x02\x00"),
];

#[test]
fn an_audio_state_has_the_specs_layout() {
    for (state, bytes) in STATES {
        assert_eq!(encode_state(state), Ok(bytes), "{state:?}");
        assert_eq!(decode_state(&bytes), Ok(state), "{state:?}");
    }
}

/// Every single-byte change of a valid message decodes exactly when the spec admits it: the
/// `RDXI` version 1 prefix, kind 0x89, a state of 0 to 2 and a reserved byte of 0. Only the
/// spec's length decodes, so a shorter message or one with a tail is refused, whatever it
/// begins with.
#[test]
fn an_audio_state_decodes_only_what_the_spec_admits() {
    let admitted = |bytes: &[u8]| {
        bytes.len() == AUDIO_STATE_LEN
            && bytes[..6] == *b"RDXI\x01\x89"
            && bytes[6] <= 2
            && bytes[7] == 0
    };
    for (_, base) in STATES {
        for at in 0..AUDIO_STATE_LEN {
            for value in 0..=u8::MAX {
                let mut bytes = base;
                bytes[at] = value;
                let decoded = decode_state(&bytes);
                assert_eq!(
                    decoded.is_ok(),
                    admitted(&bytes),
                    "byte {at} = {value:#04x}"
                );
                if let Ok(state) = decoded {
                    assert_eq!(encode_state(state), Ok(bytes), "byte {at} = {value:#04x}");
                }
            }
        }
        for len in (0..=64).filter(|len| *len != AUDIO_STATE_LEN) {
            let mut bytes = base.to_vec();
            bytes.resize(len, 0);
            assert_eq!(decode_state(&bytes), Err(Malformed), "length {len}");
        }
    }
}
