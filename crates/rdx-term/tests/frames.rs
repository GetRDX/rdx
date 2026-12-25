//! The frames `rdx-term` writes, against the frames the Node helper writes
//! (`tests/fixtures/frames.ndjson`, taken from `apps/ios/StdioHelper/PROTOCOL.md`).

use rdx_term::protocol::limits::MAX_FRAME_BYTES;
use rdx_term::protocol::{
    encode_frame, error_frame, Base64Bytes, ErrorCode, Frame, PaneOutputFrame,
};

const FIXTURES: &str = include_str!("fixtures/frames.ndjson");
const EPOCH: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

#[test]
fn every_fixture_frame_reads_and_writes_back_byte_for_byte() {
    for line in FIXTURES.lines() {
        let frame: Frame = serde_json::from_str(line).unwrap_or_else(|error| {
            panic!("fixture did not read: {error}: {line}");
        });
        let encoded = encode_frame(&frame).expect("fixture frame encodes");
        assert_eq!(String::from_utf8(encoded).unwrap(), format!("{line}\n"));
    }
}

#[test]
fn a_frame_of_another_protocol_version_or_shape_is_refused() {
    let ready = FIXTURES.lines().next().unwrap();
    for drifted in [
        ready.replace(r#""version":2"#, r#""version":1"#),
        ready.replace(
            r#""protocol":"stdio-tmux""#,
            r#""protocol":"stdio-agent-chat""#,
        ),
        ready.replace(r#""type":"ready""#, r#""type":"hello""#),
        ready.replace(r#""tmux_version""#, r#""columns":1,"tmux_version""#),
        ready.replace(r#""protocol":"stdio-tmux","#, ""),
    ] {
        assert!(
            serde_json::from_str::<Frame>(&drifted).is_err(),
            "accepted {drifted}"
        );
    }
}

fn output_frame(data_bytes: usize) -> Frame {
    Frame::PaneOutput(PaneOutputFrame {
        server_epoch: EPOCH.into(),
        revision: 1,
        topology_revision: 1,
        subscription_id: EPOCH.into(),
        pane_id: "%1".into(),
        output_seq: 0,
        data: Base64Bytes(vec![b'x'; data_bytes]),
    })
}

#[test]
fn a_frame_larger_than_the_frame_bound_is_refused_and_one_at_it_is_written() {
    let envelope = encode_frame(&output_frame(0)).unwrap().len() - 1;
    // Base64 writes 3 bytes as 4 characters, so this payload fills the frame exactly.
    let fitting = (MAX_FRAME_BYTES - envelope) / 4 * 3;
    let written = encode_frame(&output_frame(fitting)).unwrap();
    assert!(written.len() - 1 <= MAX_FRAME_BYTES);
    assert_eq!(written.last(), Some(&b'\n'));

    let refusal = encode_frame(&output_frame(fitting + 3)).unwrap_err();
    assert_eq!(refusal.code, ErrorCode::FrameTooLarge);
}

#[test]
fn an_error_frame_bounds_its_code_and_message_and_names_the_session() {
    let frame = error_frame(
        "bad\ncode",
        "line one\nline two\u{9b}",
        true,
        Some("input-1"),
        Some((EPOCH, 20)),
    );
    let encoded = encode_frame(&Frame::Error(frame)).unwrap();
    assert_eq!(
        String::from_utf8(encoded).unwrap(),
        format!(
            "{{\"protocol\":\"stdio-tmux\",\"version\":2,\"type\":\"error\",\"request_id\":\"input-1\",\
             \"server_epoch\":\"{EPOCH}\",\"revision\":20,\"code\":\"bad code\",\
             \"message\":\"line one line two \",\"fatal\":true}}\n"
        )
    );
}

#[test]
fn an_error_frame_cuts_on_a_character_boundary_and_never_writes_an_empty_code() {
    let long_code = format!("{}é", "c".repeat(127));
    let frame = error_frame(&long_code, &"m".repeat(3_000), false, None, None);
    assert_eq!(frame.code, "c".repeat(127));
    assert_eq!(frame.message.len(), 2_048);
    assert_eq!(frame.request_id, None);
    assert_eq!(frame.server_epoch, None);
    assert_eq!(frame.revision, None);

    let empty = error_frame("", "", false, None, None);
    assert_eq!(empty.code, "tmux_helper_error");
    assert_eq!(empty.message, "tmux helper error");
}
