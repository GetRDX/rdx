use super::*;

/// The numbers are the spec's ("Stats and reasons", wire numbers from 0), and every
/// other byte keeps its number as `Other`, which writes it back unchanged.
#[test]
fn each_enum_has_the_specs_numbers_and_keeps_an_unknown_one() {
    fn check<T: Copy + PartialEq + std::fmt::Debug>(
        spec: &[T],
        from_wire: fn(u8) -> T,
        wire: fn(T) -> u8,
        other: fn(u8) -> T,
    ) {
        for number in 0..=u8::MAX {
            let value = from_wire(number);
            match spec.get(usize::from(number)) {
                Some(known) => assert_eq!(value, *known, "number {number}"),
                None => assert_eq!(value, other(number), "number {number}"),
            }
            assert_eq!(wire(value), number, "{value:?}");
        }
    }
    use Change as G;
    use Condition as C;
    use Reason as R;
    check(
        &[
            C::Good,
            C::BandwidthLimited,
            C::Lossy,
            C::HighJitter,
            C::Relayed,
            C::HostBusy,
            C::ViewerBusy,
            C::Metered,
        ],
        C::from_wire,
        C::wire,
        C::Other,
    );
    check(
        &[
            G::None,
            G::SizeDown,
            G::SizeUp,
            G::FpsDown,
            G::FpsUp,
            G::Sharper,
            G::Softer,
            G::CeilingDown,
            G::CeilingUp,
        ],
        G::from_wire,
        G::wire,
        G::Other,
    );
    check(
        &[
            R::None,
            R::Requested,
            R::Window,
            R::Bandwidth,
            R::Loss,
            R::Relay,
            R::EncoderSlow,
            R::DecoderSlow,
            R::DisplayRate,
            R::Metered,
            R::Recovered,
            R::ProbeFailed,
            R::HostLimit,
        ],
        R::from_wire,
        R::wire,
        R::Other,
    );
}

fn report() -> Report {
    Report {
        display_refresh_hz: 120,
        tailscale_route: TailscaleRoute::PeerRelay,
        decode_p90: 0x0102,
        present_p90: 0x0304,
        frames_decoded: 0x0506,
        frames_presented: 0x0708,
        interval_ms: 1000,
    }
}

fn request(report: Option<Report>) -> Request {
    Request {
        manual: true,
        network_expensive: false,
        network_constrained: true,
        sound_may_reduce: true,
        serial: 0xBEEF,
        scale_permille: 700,
        priority: 3,
        max_fps: 60,
        max_bitrate_kbps: 4000,
        report,
    }
}

/// `request(Some(report()))` written out from the spec's QUALITY_REQUEST table.
#[rustfmt::skip]
const REQUEST_WITH_REPORT: [u8; REQUEST_LEN] = [
    b'R', b'D', b'X', b'I', 0x01, 0x44, // magic, wire version, kind
    0x01, // quality_version
    0b0001_1101, // manual, constrained, report, sound may reduce
    0xBE, 0xEF, // serial
    0x02, 0xBC, // scale 700
    3,    // priority
    60,   // max_fps
    0x00, 0x00, 0x0F, 0xA0, // 4000 kbps
    0, 0, // reserved
    120, 3, // refresh, peer relay
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, // p90s, frame counts
    0x03, 0xE8, // interval 1000 ms
];

fn request_without_report_bytes() -> [u8; REQUEST_LEN] {
    let mut bytes = REQUEST_WITH_REPORT;
    bytes[7] &= !REQUEST_REPORT;
    bytes[20..].fill(0);
    bytes
}

fn state() -> State {
    State {
        manual: false,
        size_clamped: true,
        fps_clamped: false,
        bitrate_clamped: true,
        size_change_pending: true,
        sound: None,
        serial: 0x1234,
        native_width: 3456,
        native_height: 2234,
        capture_width: 1728,
        capture_height: 1117,
        fps_cap: 120,
        max_qp: 36,
        target_bitrate_kbps: 0x0001_E240,
        ceiling_kbps: 100_000,
        fec_percent: 10,
        condition: Condition::BandwidthLimited,
        last_change: Change::SizeDown,
        last_reason: Reason::Bandwidth,
        last_change_age_ms: 0x0A0B_0C0D,
        floor_long_edge: 960,
        fps_bound: 120,
        live_size: true,
        live_max_qp: false,
        live_fps: true,
    }
}

/// `state()` written out from the spec's QUALITY_STATE table.
#[rustfmt::skip]
const STATE_BYTES: [u8; STATE_LEN] = [
    b'R', b'D', b'X', b'I', 0x01, 0x88, // magic, wire version, kind
    0x01, // quality_version
    0b0111_1010, // clamped size and bitrate, size pending, sound bits 3 (none)
    0x12, 0x34, // serial
    0x0D, 0x80, 0x08, 0xBA, // native 3456 x 2234
    0x06, 0xC0, 0x04, 0x5D, // capture 1728 x 1117
    120,  // frame-rate cap
    36,   // max_qp
    0x00, 0x01, 0xE2, 0x40, // target
    0x00, 0x01, 0x86, 0xA0, // ceiling 100000
    10,   // fec percent
    1, 1, 3, // bandwidth limited, size down, bandwidth
    0x0A, 0x0B, 0x0C, 0x0D, // age
    0x03, 0xC0, // floor 960
    120,  // frame-rate bound
    0b0000_0101, // live size and frame rate
];

#[test]
fn a_request_has_the_specs_layout() {
    assert_eq!(
        encode_request(request(Some(report()))),
        Ok(REQUEST_WITH_REPORT)
    );
    assert_eq!(
        decode_request(&REQUEST_WITH_REPORT),
        Ok(request(Some(report())))
    );
    let without = request_without_report_bytes();
    assert_eq!(encode_request(request(None)), Ok(without));
    assert_eq!(decode_request(&without), Ok(request(None)));
}

/// In step 3 the host has no sound point and sends bits 5-6 as 3; neither side refuses it.
#[test]
fn a_state_has_the_specs_layout() {
    assert_eq!(encode_state(state()), Ok(STATE_BYTES));
    assert_eq!(decode_state(&STATE_BYTES), Ok(state()));
    for (sound, bits) in [
        (Some(SoundPoint::Full), 0),
        (Some(SoundPoint::Reduced), 1),
        (Some(SoundPoint::Paused), 2),
        (None, 3),
    ] {
        let mut bytes = STATE_BYTES;
        bytes[7] = (bytes[7] & !STATE_SOUND_MASK) | (bits << STATE_SOUND_SHIFT);
        let state = State { sound, ..state() };
        assert_eq!(encode_state(state), Ok(bytes), "{sound:?}");
        assert_eq!(decode_state(&bytes), Ok(state), "{sound:?}");
    }
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

/// Whether the spec's QUALITY_REQUEST table admits `bytes`, read field by field. The
/// version-1 prefix is held to the version-1 rules at every version; only the tail of a
/// later version is free.
fn request_admitted(bytes: &[u8]) -> bool {
    let flags = bytes[7];
    let scale = u16_at(bytes, 10);
    let fps = bytes[13];
    let bitrate = u32::from_be_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
    let report_ok = if flags & REQUEST_REPORT == 0 {
        bytes[20..32].iter().all(|byte| *byte == 0)
    } else {
        bytes[21] <= 3
    };
    bytes[..6] == *b"RDXI\x01\x44"
        && version_admitted(bytes[6], bytes.len(), REQUEST_LEN)
        && flags & 0xE0 == 0
        && (1..=1000).contains(&scale)
        && bytes[12] <= 4
        && (fps == 0 || (5..=240).contains(&fps))
        && (bitrate == 0 || bitrate >= 500)
        && bytes[18..20] == [0, 0]
        && report_ok
}

/// The same for QUALITY_STATE: only flag bit 7 and byte 39's bits 3-7 are reserved; every
/// enum number is read, the unknown ones as `Other`.
fn state_admitted(bytes: &[u8]) -> bool {
    bytes[..6] == *b"RDXI\x01\x88"
        && version_admitted(bytes[6], bytes.len(), STATE_LEN)
        && bytes[7] & 0x80 == 0
        && bytes[39] & 0xF8 == 0
}

fn version_admitted(version: u8, len: usize, version_1_len: usize) -> bool {
    match version {
        0 => false,
        1 => len == version_1_len,
        _ => (version_1_len..=64).contains(&len),
    }
}

/// Every single-byte change of `base` decodes exactly when the spec admits it, and a
/// version-1 message that decodes writes back byte for byte, so nothing is read wrong or
/// dropped.
fn sweep_single_bytes<T: std::fmt::Debug>(
    base: &[u8],
    admitted: fn(&[u8]) -> bool,
    decode: fn(&[u8]) -> Result<T, Malformed>,
    encode: fn(T) -> Result<Vec<u8>, Malformed>,
) -> (usize, usize) {
    let (mut accepted, mut refused) = (0, 0);
    for at in 0..base.len() {
        for value in 0..=u8::MAX {
            let mut bytes = base.to_vec();
            bytes[at] = value;
            let decoded = decode(&bytes);
            assert_eq!(
                decoded.is_ok(),
                admitted(&bytes),
                "byte {at} = {value:#04x}"
            );
            match decoded {
                Ok(message) if bytes[6] == QUALITY_VERSION => {
                    assert_eq!(encode(message), Ok(bytes), "byte {at} = {value:#04x}");
                    accepted += 1;
                }
                Ok(_) => accepted += 1,
                Err(_) => refused += 1,
            }
        }
    }
    (accepted, refused)
}

fn encode_request_vec(request: Request) -> Result<Vec<u8>, Malformed> {
    encode_request(request).map(Vec::from)
}

fn encode_state_vec(state: State) -> Result<Vec<u8>, Malformed> {
    encode_state(state).map(Vec::from)
}

/// A version-2 message of the longest accepted length, its tail not zero.
fn version_2(base: &[u8]) -> Vec<u8> {
    let mut bytes = base.to_vec();
    bytes[6] = 2;
    bytes.resize(MAX_LEN, 0xA5);
    bytes
}

#[test]
fn a_request_decodes_only_what_the_spec_admits() {
    for base in [
        REQUEST_WITH_REPORT.to_vec(),
        request_without_report_bytes().to_vec(),
        version_2(&REQUEST_WITH_REPORT),
        version_2(&request_without_report_bytes()),
    ] {
        let (accepted, refused) =
            sweep_single_bytes(&base, request_admitted, decode_request, encode_request_vec);
        // Each base has changes on both sides, so neither outcome is vacuous.
        assert!(accepted > 0 && refused > 0, "{accepted} {refused}");
    }
}

#[test]
fn a_state_decodes_only_what_the_spec_admits() {
    for base in [STATE_BYTES.to_vec(), version_2(&STATE_BYTES)] {
        let (accepted, refused) =
            sweep_single_bytes(&base, state_admitted, decode_state, encode_state_vec);
        assert!(accepted > 0 && refused > 0, "{accepted} {refused}");
    }
}

/// Version 1 has exactly its length; a later version is read from its version-1 prefix
/// from that length up to [`MAX_LEN`], its tail ignored; nothing else decodes.
fn sweep_lengths<T: PartialEq + std::fmt::Debug>(
    base: &[u8],
    decode: fn(&[u8]) -> Result<T, Malformed>,
) {
    let expected = decode(base).expect("the base decodes");
    for version in [1, 2, u8::MAX] {
        for len in 0..=MAX_LEN + 16 {
            let mut bytes = base.to_vec();
            bytes[6] = version;
            bytes.resize(len, 0xA5);
            let admitted = version_admitted(version, len, base.len());
            let decoded = decode(&bytes);
            if admitted {
                assert_eq!(
                    decoded.as_ref(),
                    Ok(&expected),
                    "version {version}, {len} bytes"
                );
            } else {
                assert_eq!(decoded, Err(Malformed), "version {version}, {len} bytes");
            }
        }
    }
}

#[test]
fn only_the_versioned_lengths_decode() {
    sweep_lengths(&REQUEST_WITH_REPORT, decode_request);
    sweep_lengths(&request_without_report_bytes(), decode_request);
    sweep_lengths(&STATE_BYTES, decode_state);
}

#[test]
fn a_request_with_a_setting_outside_its_wire_range_is_not_encoded() {
    let base = request(None);
    let refused = [
        Request {
            scale_permille: 0,
            ..base
        },
        Request {
            scale_permille: 1001,
            ..base
        },
        Request {
            priority: 5,
            ..base
        },
        Request { max_fps: 1, ..base },
        Request { max_fps: 4, ..base },
        Request {
            max_fps: 241,
            ..base
        },
        Request {
            max_bitrate_kbps: 1,
            ..base
        },
        Request {
            max_bitrate_kbps: 499,
            ..base
        },
    ];
    for request in refused {
        assert_eq!(encode_request(request), Err(Malformed), "{request:?}");
    }
    let edges = [
        Request {
            scale_permille: 1,
            ..base
        },
        Request {
            scale_permille: 1000,
            ..base
        },
        Request {
            priority: 0,
            ..base
        },
        Request {
            priority: 4,
            ..base
        },
        Request { max_fps: 0, ..base },
        Request { max_fps: 5, ..base },
        Request {
            max_fps: 240,
            ..base
        },
        Request {
            max_bitrate_kbps: 0,
            ..base
        },
        Request {
            max_bitrate_kbps: 500,
            ..base
        },
        Request {
            max_bitrate_kbps: u32::MAX,
            ..base
        },
    ];
    for request in edges {
        let bytes = encode_request(request).expect("an edge of the range is encoded");
        assert_eq!(decode_request(&bytes), Ok(request));
    }
}

/// An `Other` of a known number would be read back as the known variant, so it is refused;
/// an `Other` of an unknown number goes out as that number.
#[test]
fn a_state_carrying_a_known_number_as_other_is_not_encoded() {
    let base = state();
    for number in 0..=u8::MAX {
        let cases = [
            (
                State {
                    condition: Condition::Other(number),
                    ..base
                },
                Condition::from_wire(number) == Condition::Other(number),
            ),
            (
                State {
                    last_change: Change::Other(number),
                    ..base
                },
                Change::from_wire(number) == Change::Other(number),
            ),
            (
                State {
                    last_reason: Reason::Other(number),
                    ..base
                },
                Reason::from_wire(number) == Reason::Other(number),
            ),
        ];
        for (state, is_unknown) in cases {
            match encode_state(state) {
                Ok(bytes) => {
                    assert!(is_unknown, "{state:?}");
                    assert_eq!(decode_state(&bytes), Ok(state));
                }
                Err(Malformed) => assert!(!is_unknown, "{state:?}"),
            }
        }
    }
}

#[test]
fn shared_settings_keep_the_native_defaults_presets_and_wire_ranges() {
    assert_eq!(
        Settings::default(),
        Settings {
            manual: true,
            scale_permille: 1000,
            priority: 2,
            max_fps: 0,
            max_bitrate_kbps: 0,
            reduce_audio: false
        }
    );
    assert_eq!(
        Settings::preset(Preset::Native),
        Settings {
            priority: 4,
            ..Settings::default()
        }
    );
    assert_eq!(
        Settings::preset(Preset::SharpText),
        Settings {
            priority: 4,
            max_fps: 60,
            ..Settings::default()
        }
    );
    assert_eq!(
        Settings::preset(Preset::SmoothMotion),
        Settings {
            priority: 0,
            ..Settings::default()
        }
    );
    assert_eq!(
        Settings::preset(Preset::LowBandwidth),
        Settings {
            scale_permille: 500,
            priority: 1,
            max_fps: 30,
            max_bitrate_kbps: 4000,
            ..Settings::default()
        }
    );
    for invalid in [
        Settings {
            scale_permille: 0,
            ..Settings::default()
        },
        Settings {
            priority: 5,
            ..Settings::default()
        },
        Settings {
            max_fps: 4,
            ..Settings::default()
        },
        Settings {
            max_bitrate_kbps: 499,
            ..Settings::default()
        },
    ] {
        assert!(!invalid.valid(), "{invalid:?}");
    }
}
