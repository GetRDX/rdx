use super::*;

fn select() -> Select {
    Select {
        display: 3,
        serial: 0xBEEF,
    }
}

/// `select()` written out from the spec's DISPLAY_SELECT table.
const SELECT_BYTES: [u8; SELECT_LEN] = *b"RDXI\x01\x45\x01\x03\xBE\xEF";

fn ready() -> Ready {
    Ready {
        picture_gen: 0x1234,
    }
}

/// `ready()` written out from the spec's DISPLAY_READY table.
const READY_BYTES: [u8; READY_LEN] = *b"RDXI\x01\x46\x01\x00\x12\x34";

fn built_in() -> Entry {
    Entry {
        id: 1,
        is_main: true,
        is_built_in: true,
        is_mirrored: false,
        is_selectable: true,
        pixel_width: 3456,
        pixel_height: 2234,
        scale_percent: 200,
        x: 0,
        y: 0,
        width: 1728,
        height: 1117,
        refresh_hz: 120,
        rotation: 0,
    }
}

/// A display left of and above the main one, mirrored by another and not selectable.
fn external() -> Entry {
    Entry {
        id: 2,
        is_main: false,
        is_built_in: false,
        is_mirrored: true,
        is_selectable: false,
        pixel_width: 2560,
        pixel_height: 1440,
        scale_percent: 100,
        x: -2560,
        y: -300,
        width: 2560,
        height: 1440,
        refresh_hz: 60,
        rotation: 1,
    }
}

fn state() -> State {
    State {
        is_input_held: true,
        has_more_displays: false,
        list_rev: 0x0102,
        picture_gen: 0x0304,
        layout_gen: 0x0506,
        select_serial: 0x0708,
        select_result: SelectResult::CaptureFailed,
        reason: PictureReason::GeometryChanged,
        current_display: 2,
        displays: vec![built_in(), external()],
    }
}

/// `state()` written out from the spec's DISPLAY_STATE and entry tables.
#[rustfmt::skip]
const STATE_BYTES: [u8; 72] = [
    b'R', b'D', b'X', b'I', 0x01, 0x8a, // magic, wire version, kind
    0x01, // displays_version
    0b0000_0001, // input held until DISPLAY_READY
    0x01, 0x02, // list_rev
    0x03, 0x04, // picture_gen
    0x05, 0x06, // layout_gen
    0x07, 0x08, // select_serial
    2,    // select_result: capture failed
    3,    // reason: geometry changed
    2,    // current display
    2,    // n
    24,   // entry length
    0, 0, 0, // reserved
    // Entry 1: main and built in.
    1, 0b0000_0011,
    0x0D, 0x80, 0x08, 0xBA, // 3456 x 2234 pixels
    0x00, 0xC8, // scale 200
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // at 0, 0
    0x06, 0xC0, 0x04, 0x5D, // 1728 x 1117 points
    0x00, 0x78, // 120 Hz
    0, 0, // rotation, reserved
    // Entry 2: mirrored and not selectable.
    2, 0b0000_1100,
    0x0A, 0x00, 0x05, 0xA0, // 2560 x 1440 pixels
    0x00, 0x64, // scale 100
    0xFF, 0xFF, 0xF6, 0x00, 0xFF, 0xFF, 0xFE, 0xD4, // at -2560, -300
    0x0A, 0x00, 0x05, 0xA0, // 2560 x 1440 points
    0x00, 0x3C, // 60 Hz
    1, 0, // one quarter turn, reserved
];

/// A host with no display to show: current id 0 and an empty list.
fn empty_state() -> State {
    State {
        is_input_held: true,
        has_more_displays: false,
        list_rev: 9,
        picture_gen: 4,
        layout_gen: 7,
        select_serial: 0,
        select_result: SelectResult::Applied,
        reason: PictureReason::DisplayRemoved,
        current_display: 0,
        displays: Vec::new(),
    }
}

#[test]
fn each_message_has_the_specs_layout() {
    assert_eq!(encode_select(select()), Ok(SELECT_BYTES));
    assert_eq!(decode_select(&SELECT_BYTES), Ok(select()));
    assert_eq!(encode_ready(ready()), Ok(READY_BYTES));
    assert_eq!(decode_ready(&READY_BYTES), Ok(ready()));
    assert_eq!(encode_state(&state()), Ok(STATE_BYTES.to_vec()));
    assert_eq!(decode_state(&STATE_BYTES), Ok(state()));
    let empty = encode_state(&empty_state()).unwrap();
    assert_eq!(
        empty,
        b"RDXI\x01\x8a\x01\x01\x00\x09\x00\x04\x00\x07\x00\x00\x00\x02\x00\x00\x18\x00\x00\x00"
    );
    assert_eq!(decode_state(&empty), Ok(empty_state()));
}

/// The numbers are the spec's (DISPLAY_STATE bytes 16 and 17), and every other byte keeps
/// its number as `Other`, which writes it back unchanged: an unknown one reads as "other".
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
    use PictureReason as P;
    use SelectResult as S;
    check(
        &[S::Applied, S::NoSuchDisplay, S::CaptureFailed],
        S::from_wire,
        S::wire,
        S::Other,
    );
    check(
        &[
            P::SessionStart,
            P::Requested,
            P::DisplayRemoved,
            P::GeometryChanged,
            P::CaptureFailed,
        ],
        P::from_wire,
        P::wire,
        P::Other,
    );
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

/// The spec's versioning: version 0 never; version 1 exactly its length; a later version
/// at least it.
fn version_admitted(version: u8, len: usize, version_1_len: usize) -> bool {
    match version {
        0 => false,
        1 => len == version_1_len,
        _ => len >= version_1_len,
    }
}

/// Whether the spec's DISPLAY_SELECT table admits `bytes`, read field by field.
fn select_admitted(bytes: &[u8]) -> bool {
    bytes.len() >= SELECT_LEN
        && bytes[..6] == *b"RDXI\x01\x45"
        && version_admitted(bytes[6], bytes.len(), SELECT_LEN)
        && bytes[7] != 0
        && u16_at(bytes, 8) != 0
}

/// The same for DISPLAY_READY: byte 7 is reserved; every picture_gen is read.
fn ready_admitted(bytes: &[u8]) -> bool {
    bytes.len() >= READY_LEN
        && bytes[..6] == *b"RDXI\x01\x46"
        && version_admitted(bytes[6], bytes.len(), READY_LEN)
        && bytes[7] == 0
}

/// The same for DISPLAY_STATE. Flag bits 2-7, bytes 21-23, entry flag bits 4-7 and each
/// entry's byte 23 are reserved; n is at most 16 and the entry length 24 in version 1, at
/// least 24 later; ids are 1-255, none twice, and rotations 0-3. Entries follow the 24-byte header, one
/// every entry length, and a later version's bytes past them are its own.
fn state_admitted(bytes: &[u8]) -> bool {
    if bytes.len() < 24 || bytes[..6] != *b"RDXI\x01\x8a" {
        return false;
    }
    let (version, n, entry_len) = (bytes[6], usize::from(bytes[19]), usize::from(bytes[20]));
    let lengths = match version {
        0 => false,
        1 => entry_len == 24 && bytes.len() == 24 + 24 * n,
        _ => entry_len >= 24 && bytes.len() >= 24 + entry_len * n,
    };
    let entry_admitted = |at: usize| {
        bytes[at] != 0 && bytes[at + 1] & 0xF0 == 0 && bytes[at + 22] <= 3 && bytes[at + 23] == 0
    };
    let are_ids_distinct = || {
        let ids: Vec<u8> = (0..n).map(|index| bytes[24 + index * entry_len]).collect();
        (0..n).all(|index| !ids[..index].contains(&ids[index]))
    };
    lengths
        && bytes[7] & 0xFC == 0
        && n <= 16
        && bytes[21..24] == [0, 0, 0]
        && (0..n).all(|index| entry_admitted(24 + index * entry_len))
        && are_ids_distinct()
}

/// Every single-byte change of `base` decodes exactly when the spec admits it, and a
/// version-1 message that decodes writes back byte for byte, so nothing is read wrong or
/// dropped. Returns how many changes were accepted and how many refused.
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
                Ok(message) if bytes[6] == DISPLAYS_VERSION => {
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

fn encode_select_vec(select: Select) -> Result<Vec<u8>, Malformed> {
    encode_select(select).map(Vec::from)
}

fn encode_ready_vec(ready: Ready) -> Result<Vec<u8>, Malformed> {
    encode_ready(ready).map(Vec::from)
}

fn encode_state_vec(state: State) -> Result<Vec<u8>, Malformed> {
    encode_state(&state)
}

/// A version-2 message of `base`: version 2 and eight more bytes that are not zero.
fn version_2(base: &[u8]) -> Vec<u8> {
    let mut bytes = base.to_vec();
    bytes[6] = 2;
    bytes.resize(base.len() + 8, 0xA5);
    bytes
}

/// A version-2 DISPLAY_STATE of version-1 `base`: each entry four bytes longer and eight
/// bytes after the entries, none of them zero.
fn state_version_2(base: &[u8]) -> Vec<u8> {
    let mut bytes = base[..24].to_vec();
    bytes[6] = 2;
    bytes[20] = 28;
    for entry in base[24..].chunks(24) {
        bytes.extend_from_slice(entry);
        bytes.extend_from_slice(&[0xA5; 4]);
    }
    bytes.extend_from_slice(&[0xA5; 8]);
    bytes
}

#[test]
fn a_select_and_a_ready_decode_only_what_the_spec_admits() {
    for base in [SELECT_BYTES.to_vec(), version_2(&SELECT_BYTES)] {
        let (accepted, refused) =
            sweep_single_bytes(&base, select_admitted, decode_select, encode_select_vec);
        // Each base has changes on both sides, so neither outcome is vacuous.
        assert!(accepted > 0 && refused > 0, "{accepted} {refused}");
    }
    for base in [READY_BYTES.to_vec(), version_2(&READY_BYTES)] {
        let (accepted, refused) =
            sweep_single_bytes(&base, ready_admitted, decode_ready, encode_ready_vec);
        assert!(accepted > 0 && refused > 0, "{accepted} {refused}");
    }
}

#[test]
fn a_state_decodes_only_what_the_spec_admits() {
    let empty = encode_state(&empty_state()).unwrap();
    for base in [
        STATE_BYTES.to_vec(),
        state_version_2(&STATE_BYTES),
        empty.clone(),
        state_version_2(&empty),
    ] {
        let (accepted, refused) =
            sweep_single_bytes(&base, state_admitted, decode_state, encode_state_vec);
        assert!(accepted > 0 && refused > 0, "{accepted} {refused}");
    }
}

/// Version 1 has exactly its length; a later version is read from its version-1 bytes at
/// any length from that one, the rest ignored; nothing else decodes.
#[test]
fn only_the_versioned_lengths_decode() {
    fn sweep<T: PartialEq + std::fmt::Debug>(
        base: &[u8],
        decode: fn(&[u8]) -> Result<T, Malformed>,
    ) {
        let expected = decode(base).expect("the base decodes");
        for version in [1, 2, u8::MAX] {
            for len in 0..=base.len() + 64 {
                let mut bytes = base.to_vec();
                bytes[6] = version;
                bytes.resize(len, 0xA5);
                let decoded = decode(&bytes);
                if version_admitted(version, len, base.len()) {
                    assert_eq!(decoded.as_ref(), Ok(&expected), "{version} {len}");
                } else {
                    assert_eq!(decoded, Err(Malformed), "{version} {len}");
                }
            }
        }
    }
    sweep(&SELECT_BYTES, decode_select);
    sweep(&READY_BYTES, decode_ready);
    sweep(&STATE_BYTES, decode_state);
    sweep(&encode_state(&empty_state()).unwrap(), decode_state);
}

/// A later version that lengthens each entry is read entry by entry at its own length, and
/// one whose entries are shorter than version 1's is refused.
#[test]
fn a_later_state_is_read_by_its_entry_length() {
    let longer = state_version_2(&STATE_BYTES);
    assert_eq!(decode_state(&longer), Ok(state()));
    for entry_len in [0, 1, 23] {
        let mut short = longer.clone();
        short[20] = entry_len;
        short.truncate(24 + 2 * usize::from(entry_len));
        assert_eq!(decode_state(&short), Err(Malformed), "{entry_len}");
    }
    let mut cut = longer;
    cut.truncate(24 + 28 + 27);
    assert_eq!(
        decode_state(&cut),
        Err(Malformed),
        "a second entry cut short"
    );
}

/// At most 16 entries, at any version; a host with more lists 16 and sets flag bit 1.
#[test]
fn a_state_holds_at_most_16_displays() {
    let many = |count: u8| State {
        has_more_displays: count == 16,
        current_display: 1,
        displays: (1..=count)
            .map(|id| Entry {
                id,
                is_main: id == 1,
                ..external()
            })
            .collect(),
        ..state()
    };
    let sixteen = encode_state(&many(16)).unwrap();
    assert_eq!(sixteen.len(), MAX_STATE_LEN);
    assert_eq!(decode_state(&sixteen), Ok(many(16)));
    assert_eq!(encode_state(&many(17)), Err(Malformed));

    let mut seventeen = sixteen.clone();
    seventeen[19] = 17;
    seventeen.extend_from_slice(&sixteen[24..48]);
    seventeen[24 * 17] = 17;
    assert_eq!(decode_state(&seventeen), Err(Malformed));
    assert_eq!(decode_state(&state_version_2(&seventeen)), Err(Malformed));
}

/// What a receiver would refuse is never written: a host that sent it would end its
/// viewer's session, a viewer its own.
#[test]
fn a_value_the_layout_cannot_carry_is_not_encoded() {
    for refused in [
        Select {
            display: 0,
            ..select()
        },
        Select {
            serial: 0,
            ..select()
        },
    ] {
        assert_eq!(encode_select(refused), Err(Malformed), "{refused:?}");
    }
    let with_entry = |entry: Entry| State {
        displays: vec![entry],
        ..state()
    };
    for refused in [
        with_entry(Entry {
            id: 0,
            ..external()
        }),
        with_entry(Entry {
            rotation: 4,
            ..external()
        }),
        State {
            displays: vec![
                external(),
                Entry {
                    id: 2,
                    ..built_in()
                },
            ],
            ..state()
        },
        State {
            select_result: SelectResult::Other(1),
            ..state()
        },
        State {
            reason: PictureReason::Other(4),
            ..state()
        },
    ] {
        assert_eq!(encode_state(&refused), Err(Malformed), "{refused:?}");
    }
    let unknown = State {
        select_result: SelectResult::Other(3),
        reason: PictureReason::Other(5),
        ..state()
    };
    assert_eq!(decode_state(&encode_state(&unknown).unwrap()), Ok(unknown));
}

/// "At or after" for the 16-bit counters: (a - b) mod 65536 < 32768.
#[test]
fn at_or_after_holds_across_the_wrap() {
    for (a, b, expected) in [
        (5, 5, true),
        (6, 5, true),
        (5, 6, false),
        (0, u16::MAX, true),
        (u16::MAX, 0, false),
        (3, 65530, true),
        (32767, 0, true),
        (32768, 0, false),
        (0, 32768, false),
        (0, 32769, true),
    ] {
        assert_eq!(is_at_or_after(a, b), expected, "{a} {b}");
    }
}

const fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

/// The spec's rates: a viewer sender goes out at most four times a second however fast the
/// person chooses, and the host applies at most two switches a second; in both the newest
/// value wins and the last one is delivered once the spacing allows.
#[test]
fn spacing_lets_the_newest_through_at_most_once_an_interval() {
    for (interval, offers, most_in_a_second) in [(SEND_INTERVAL, 100, 4), (SWITCH_INTERVAL, 20, 2)]
    {
        let mut spacing = Spacing::new(interval);
        let step = 1000 / offers;
        let mut delivered = Vec::new();
        for at in 0..2000 {
            if at % step == 0 && at < 1000 {
                spacing.offer(at);
            }
            if let Some(value) = spacing.take(ms(at)) {
                delivered.push((at, value));
            }
        }
        let within_first_second = delivered.iter().filter(|(at, _)| *at < 1000).count();
        assert!(
            within_first_second <= most_in_a_second,
            "{interval:?}: {delivered:?}"
        );
        assert_eq!(delivered[0], (0, 0), "the first goes at once");
        assert_eq!(
            delivered.last().map(|(_, value)| *value),
            Some(1000 - step),
            "{interval:?}: the last is delivered"
        );
        assert!(
            delivered
                .windows(2)
                .all(|pair| ms(pair[1].0 - pair[0].0) >= interval),
            "{interval:?}: {delivered:?}"
        );
        assert_eq!(spacing.due_at(), None, "nothing is owed after the last");
    }
}

/// A value that could not go out (a full lane) stays owed and due: looking does not spend
/// the interval.
#[test]
fn a_due_value_stays_owed_until_it_is_taken() {
    let mut spacing = Spacing::new(SEND_INTERVAL);
    assert_eq!(spacing.due(ms(0)), None);
    spacing.offer(1);
    assert_eq!(spacing.due_at(), Some(ms(0)));
    assert_eq!(spacing.due(ms(0)), Some(1));
    assert_eq!(spacing.due(ms(10)), Some(1));
    assert_eq!(spacing.take(ms(20)), Some(1));
    spacing.offer(2);
    spacing.offer(3);
    assert_eq!(spacing.due_at(), Some(ms(270)));
    assert_eq!(spacing.take(ms(269)), None);
    assert_eq!(spacing.take(ms(270)), Some(3));
}
