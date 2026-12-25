use super::*;

/// The longest application an APP_OPEN carries, written out from the spec's table. This
/// viewer's is of version 2, which says it reads APP_ICON, in version 1's bytes; one of
/// version 1 names the same application from a viewer that does not.
#[test]
fn an_open_carries_a_bundle_identifier_of_up_to_255_bytes() {
    let app = format!("com.example.{}", "a".repeat(MAX_APP_LEN - 12));
    let bytes = encode_open(&app).unwrap();
    assert_eq!(bytes.len(), OPEN_HEADER_LEN + MAX_APP_LEN);
    assert_eq!(&bytes[..8], b"RDXI\x01\x47\x02\xff");
    let read = decode_open(&bytes).unwrap();
    assert_eq!((read.app.as_str(), read.reads_icon), (app.as_str(), true));

    let short = encode_open("com.apple.TextEdit").unwrap();
    assert_eq!(&short[..8], b"RDXI\x01\x47\x02\x12");
    assert_eq!(&short[8..], b"com.apple.TextEdit");
    let mut older = short.clone();
    older[6] = APP_WINDOW_VERSION;
    let read = decode_open(&older).unwrap();
    assert_eq!(
        (read.app.as_str(), read.reads_icon),
        ("com.apple.TextEdit", false)
    );

    // A name the host cannot open by bundle identifier never goes out, and is never read.
    for app in [
        "",
        "com.example.a b",
        "com.example/../x",
        "Café",
        &"a".repeat(256),
    ] {
        assert_eq!(encode_open(app), Err(Malformed), "{app:?}");
    }
    let mut spaced = short.clone();
    spaced[12] = b' ';
    assert_eq!(decode_open(&spaced), Err(Malformed));
}

/// A size in points, both edges 1 to [`MAX_POINTS`].
#[test]
fn a_size_request_is_in_points_and_bounded() {
    let size = Size {
        width_pt: 1200,
        height_pt: 800,
    };
    let bytes = encode_size(size).unwrap();
    assert_eq!(bytes, *b"RDXI\x01\x48\x01\x00\x04\xb0\x03\x20");
    assert_eq!(decode_size(&bytes), Ok(size));
    for (width_pt, height_pt) in [(0, 800), (1200, 0), (MAX_POINTS + 1, 800)] {
        let size = Size {
            width_pt,
            height_pt,
        };
        assert_eq!(encode_size(size), Err(Malformed));
        let mut bytes = encode_size(Size {
            width_pt: 1,
            height_pt: 1,
        })
        .unwrap();
        bytes[8..10].copy_from_slice(&width_pt.to_be_bytes());
        bytes[10..12].copy_from_slice(&height_pt.to_be_bytes());
        assert_eq!(decode_size(&bytes), Err(Malformed));
    }
    let mut reserved = bytes;
    reserved[7] = 1;
    assert_eq!(decode_size(&reserved), Err(Malformed));
}

fn shown(title: &str) -> State {
    State {
        phase: Phase::Shown,
        width_pt: 1200,
        height_pt: 800,
        scale_percent: 200,
        title_bar_pt: 28,
        title: title.to_owned(),
    }
}

/// The window's state, written out from the spec's APP_WINDOW_STATE table.
#[test]
fn a_state_says_the_windows_points_scale_title_and_phase() {
    let bytes = encode_state(&shown("Notes")).unwrap();
    #[rustfmt::skip]
    let expected = [
        b'R', b'D', b'X', b'I', 0x01, 0x8b, // magic, wire version, kind
        0x01, // app_window_version
        0x01, // phase: shown
        0x00, // end reason
        0x00, // reserved
        0x04, 0xb0, 0x03, 0x20, // 1200 x 800 points
        0x00, 0xc8, // scale 200 hundredths
        0x00, 0x1c, // title bar 28 points
        0x05, 0x00, // title length, reserved
        b'N', b'o', b't', b'e', b's',
    ];
    assert_eq!(bytes, expected);
    assert_eq!(decode_state(&bytes), Ok(shown("Notes")));

    let long = "é".repeat(MAX_TITLE_LEN / 2);
    assert_eq!(
        decode_state(&encode_state(&shown(&long)).unwrap()),
        Ok(shown(&long))
    );
    let ended = State {
        phase: Phase::Ended(EndReason::WindowClosed),
        ..shown("")
    };
    assert_eq!(
        decode_state(&encode_state(&ended).unwrap()),
        Ok(ended.clone())
    );
    let opening = State {
        phase: Phase::Opening,
        width_pt: 0,
        height_pt: 0,
        scale_percent: 0,
        title_bar_pt: 0,
        title: String::new(),
    };
    assert_eq!(decode_state(&encode_state(&opening).unwrap()), Ok(opening));
    // An end this version does not know is kept as its number.
    let mut later = encode_state(&ended).unwrap();
    later[8] = 0x40;
    let read = decode_state(&later).unwrap();
    assert_eq!(read.phase, Phase::Ended(EndReason::Other(0x40)));
}

/// Anything the version-1 layout does not hold is refused whole, and a later version's
/// appended bytes are read past.
#[test]
fn a_state_outside_the_layout_is_malformed_and_a_later_one_is_read_by_its_prefix() {
    let good = encode_state(&shown("Notes")).unwrap();
    let mut cases: Vec<Vec<u8>> = Vec::new();
    let mut edit = |at: usize, value: u8| {
        let mut bytes = good.clone();
        bytes[at] = value;
        cases.push(bytes);
    };
    edit(6, 0); // version 0
    edit(7, 3); // no such phase
    edit(8, 1); // an end reason on a window that is shown
    edit(9, 1); // reserved
    edit(18, 6); // a title longer than the message
    edit(19, 1); // reserved
    edit(20, 0xff); // a title that is not UTF-8
    let mut no_width = good.clone();
    no_width[10..12].copy_from_slice(&[0, 0]); // a shown window of 0 x 800 points
    cases.push(no_width);
    let mut no_reason = encode_state(&State {
        phase: Phase::Ended(EndReason::AppQuit),
        ..shown("")
    })
    .unwrap();
    no_reason[8] = 0;
    cases.push(no_reason);
    let mut longer = good.clone();
    longer.push(0);
    cases.push(longer);
    cases.push(good[..STATE_HEADER_LEN - 1].to_vec());
    for bytes in cases {
        assert_eq!(decode_state(&bytes), Err(Malformed), "{bytes:02x?}");
    }
    assert_eq!(
        encode_state(&shown(&"a".repeat(MAX_TITLE_LEN + 1))),
        Err(Malformed)
    );

    let mut later = good.clone();
    later[6] = 2;
    later.extend_from_slice(&[9, 9, 9]);
    assert_eq!(decode_state(&later), Ok(shown("Notes")));
    let mut open = encode_open("com.apple.Notes").unwrap();
    open[6] = 2;
    open.push(7);
    assert_eq!(
        decode_open(&open).map(|open| open.app).as_deref(),
        Ok("com.apple.Notes")
    );
}

/// A title is cut to [`MAX_TITLE_LEN`] bytes at a character's edge, never inside one.
#[test]
fn a_long_title_is_cut_at_a_character_edge() {
    let title = format!("{}€€", "a".repeat(MAX_TITLE_LEN - 4));
    let fitted = fit_title(&title);
    assert_eq!(fitted.len(), MAX_TITLE_LEN - 1);
    assert!(fitted.ends_with('€'));
    assert_eq!(fit_title("Notes"), "Notes");
}

/// The viewer's size requests: one goes once the asked size held still for
/// [`SIZE_SETTLE`], at most one each [`SIZE_INTERVAL`], the newest winning.
#[test]
fn size_requests_settle_and_are_spaced() {
    let ms = Duration::from_millis;
    let size = |width_pt| Size {
        width_pt,
        height_pt: 600,
    };
    let mut requests = SizeRequests::default();
    assert_eq!(requests.due_at(), None);
    requests.offer(size(800), ms(0));
    requests.offer(size(900), ms(200));
    assert_eq!(requests.due_at(), Some(ms(500)));
    assert_eq!(requests.take(ms(499)), None);
    // Looking at what is due leaves it owed.
    assert_eq!(requests.due(ms(500)), Some(size(900)));
    assert_eq!(requests.take(ms(500)), Some(size(900)));
    assert_eq!(requests.take(ms(900)), None);
    // Settled at 900 ms, but the one before went at 500 ms.
    requests.offer(size(1000), ms(600));
    assert_eq!(requests.due_at(), Some(ms(1000)));
    assert_eq!(requests.take(ms(999)), None);
    assert_eq!(requests.take(ms(1000)), Some(size(1000)));
    // The size already asked for is not asked again.
    requests.offer(size(1000), ms(2000));
    assert_eq!(requests.due_at(), None);
}

/// A picture of `length` bytes that starts as a PNG does.
fn picture(length: usize) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend((0..length - 8).map(|at| at as u8));
    png
}

fn icon(length: usize) -> Icon {
    Icon {
        png: picture(length),
        edge_px: 64,
    }
}

/// An icon goes in chunks of [`ICON_CHUNK_BYTES`], the last with what is left, each saying
/// its place, the whole length and the edge; written out from the spec's APP_ICON table.
#[test]
fn an_icon_goes_in_chunks_that_say_their_place() {
    let long = icon(2 * ICON_CHUNK_BYTES + 10);
    let messages = encode_icon(&long).unwrap();
    let lengths: Vec<_> = messages.iter().map(Vec::len).collect();
    let full = ICON_HEADER_LEN + ICON_CHUNK_BYTES;
    assert_eq!(lengths, [full, full, ICON_HEADER_LEN + 10]);
    #[rustfmt::skip]
    let second = [
        b'R', b'D', b'X', b'I', 0x01, 0x8c, // magic, wire version, kind
        0x01, // app_window_version
        0x01, 0x03, // index, count
        0x00, // reserved
        0x00, 0x00, 0x60, 0x0a, // 24586 bytes in all
        0x00, 0x40, // 64 pixels square
        0x30, 0x00, // 12288 bytes in this chunk
        0x00, 0x00, // reserved
    ];
    assert_eq!(messages[1][..ICON_HEADER_LEN], second);
    let mut assembly = IconAssembly::default();
    let mut whole = None;
    for (index, message) in messages.iter().enumerate() {
        let chunk = decode_icon(message).unwrap();
        assert_eq!((chunk.index, chunk.count), (index as u8, 3));
        assert_eq!((chunk.total, chunk.edge_px), (24586, 64));
        assert_eq!(chunk.bytes, &message[ICON_HEADER_LEN..]);
        whole = assembly.take(chunk).unwrap();
        assert_eq!(whole.is_some(), index == 2, "complete only with the last");
    }
    assert_eq!(whole, Some(long));

    let small = icon(900);
    let one = encode_icon(&small).unwrap();
    assert_eq!(one.len(), 1);
    let chunk = decode_icon(&one[0]).unwrap();
    assert_eq!((chunk.index, chunk.count, chunk.total), (0, 1, 900));
    assert_eq!(IconAssembly::default().take(chunk), Ok(Some(small)));

    let largest = icon(MAX_ICON_BYTES);
    assert_eq!(encode_icon(&largest).unwrap().len(), MAX_ICON_CHUNKS);
    // The host never sends what a viewer refuses.
    let mut not_png = icon(900);
    not_png.png[1] = b'Q';
    for refused in [
        Icon {
            png: Vec::new(),
            edge_px: 64,
        },
        icon(MAX_ICON_BYTES + 1),
        not_png,
        Icon {
            edge_px: 0,
            ..icon(900)
        },
        Icon {
            edge_px: MAX_ICON_PIXELS + 1,
            ..icon(900)
        },
    ] {
        assert_eq!(encode_icon(&refused), Err(Malformed), "{refused:?}");
    }
}

/// A chunk outside the version-1 layout is refused whole, and a later version's appended bytes
/// are read past.
#[test]
fn an_icon_chunk_outside_the_layout_is_malformed_and_a_later_one_is_read_by_its_prefix() {
    let messages = encode_icon(&icon(ICON_CHUNK_BYTES + 100)).unwrap();
    let good = messages[1].clone();
    assert!(decode_icon(&good).is_ok());
    let mut cases: Vec<Vec<u8>> = Vec::new();
    let mut edit = |at: usize, value: &[u8]| {
        let mut bytes = good.clone();
        bytes[at..at + value.len()].copy_from_slice(value);
        cases.push(bytes);
    };
    edit(6, &[0]); // version 0
    edit(7, &[2]); // an index past the count
    edit(8, &[0]); // no chunks
    edit(8, &[3]); // more chunks than the length needs
    edit(9, &[1]); // reserved
    edit(10, &[0, 0, 0, 0]); // no picture
    edit(10, &[0, 0, 0xc0, 0x01]); // a picture longer than an icon may be
    edit(14, &[0, 0]); // an edge of 0
    edit(14, &[1, 1]); // an edge of 257
    edit(18, &[1]); // reserved
    edit(19, &[1]); // reserved
    let mut longer = good.clone();
    longer.push(0);
    cases.push(longer);
    cases.push(good[..good.len() - 1].to_vec());
    // A part one byte short of what is left, whose message is as long as it says.
    let mut short_part = good[..good.len() - 1].to_vec();
    short_part[16..18].copy_from_slice(&99u16.to_be_bytes());
    cases.push(short_part);
    cases.push(good[..ICON_HEADER_LEN - 1].to_vec());
    let mut other_kind = good.clone();
    other_kind[5] = KIND_APP_WINDOW_STATE;
    cases.push(other_kind);
    for bytes in cases {
        assert_eq!(decode_icon(&bytes), Err(Malformed), "{:02x?}", &bytes[..20]);
    }

    let mut later = good.clone();
    later[6] = 2;
    later.extend_from_slice(&[9, 9, 9]);
    let read = decode_icon(&later).unwrap();
    assert_eq!(read, decode_icon(&good).unwrap());
}

/// The chunks of an icon come in order and of one icon: a first chunk starts one and lets go
/// of one left unfinished, and any other that does not follow the one before is malformed.
#[test]
fn chunks_of_an_icon_follow_each_other() {
    let three = encode_icon(&icon(2 * ICON_CHUNK_BYTES + 10)).unwrap();
    let two = encode_icon(&Icon {
        edge_px: 32,
        ..icon(ICON_CHUNK_BYTES + 10)
    })
    .unwrap();
    fn chunk(bytes: &[u8]) -> IconChunk<'_> {
        decode_icon(bytes).unwrap()
    }
    let mut assembly = IconAssembly::default();
    assert_eq!(
        assembly.take(chunk(&three[1])),
        Err(Malformed),
        "nothing under way"
    );

    let mut assembly = IconAssembly::default();
    assembly.take(chunk(&three[0])).unwrap();
    assert_eq!(
        assembly.take(chunk(&three[2])),
        Err(Malformed),
        "one left out"
    );

    let mut assembly = IconAssembly::default();
    assembly.take(chunk(&three[0])).unwrap();
    assert_eq!(
        assembly.take(chunk(&two[1])),
        Err(Malformed),
        "another icon's"
    );

    let mut assembly = IconAssembly::default();
    assembly.take(chunk(&three[0])).unwrap();
    assembly.take(chunk(&three[1])).unwrap();
    // A new icon in place of the unfinished one.
    assert_eq!(assembly.take(chunk(&two[0])), Ok(None));
    let done = assembly
        .take(chunk(&two[1]))
        .unwrap()
        .expect("the new icon");
    assert_eq!(done.edge_px, 32);
    assert_eq!(
        assembly.take(chunk(&two[1])),
        Err(Malformed),
        "a finished icon takes none"
    );
}
