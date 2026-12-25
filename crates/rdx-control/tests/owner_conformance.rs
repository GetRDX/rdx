use rdx_control::{
    client_owner::{
        wire::*, AttemptKey, OwnerInstance, RendererEpoch, TransferId, WindowBinding, WindowId,
    },
    viewer, ViewerOutcome,
};
use serde_json::{json, Value};
use std::io::Cursor;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
fn item(name: &str, bytes: Vec<u8>, offset: usize) -> Value {
    json!({"name":name,"valid":true,"json":serde_json::from_slice::<Value>(&bytes[offset..]).unwrap(),"frame_hex":hex(&bytes)})
}
fn invalid(name: &str, json: Value, tag: Option<u8>) -> Value {
    invalid_raw(name, serde_json::to_string(&json).unwrap(), tag)
}
fn invalid_raw(name: &str, raw: String, tag: Option<u8>) -> Value {
    let mut payload = Vec::new();
    if let Some(tag) = tag {
        payload.extend_from_slice(&[rdx_control::client_owner::wire::PARENT_PROTOCOL, tag]);
    }
    payload.extend_from_slice(raw.as_bytes());
    let mut bytes = (payload.len() as u32).to_be_bytes().to_vec();
    bytes.extend(payload);
    match tag {
        None => assert!(viewer::read(&mut Cursor::new(&bytes)).is_err()),
        Some(1) => assert!(read_parent_command(&mut Cursor::new(&bytes)).is_err()),
        Some(2) => assert!(read_parent_event(&mut Cursor::new(&bytes)).is_err()),
        _ => unreachable!(),
    }
    json!({"name":name,"valid":false,"json":serde_json::from_str::<Value>(&raw).unwrap(),"raw_json":raw,"frame_hex":hex(&bytes)})
}

fn generated() -> Value {
    let owner = OwnerInstance::from_bytes([1; 32]);
    let attempt: AttemptKey = serde_json::from_value(
        json!({"owner":"01".repeat(32),"request":"02".repeat(32),"number":3}),
    )
    .unwrap();
    let window = WindowBinding {
        window: WindowId::from_bytes([4; 32]),
        renderer: RendererEpoch(5),
    };
    let transfer = TransferId::from_bytes([6; 32]);
    let mut bootstrap = Vec::new();
    for (name, message) in [
        (
            "hello",
            viewer::Message::ViewerHello {
                nonce: "a".repeat(64),
                owner,
            },
        ),
        (
            "attached",
            viewer::Message::ViewerAttached {
                nonce: "a".repeat(64),
            },
        ),
    ] {
        let mut bytes = Vec::new();
        viewer::write(&mut bytes, message).unwrap();
        bootstrap.push(item(name, bytes, 4));
    }
    bootstrap.extend([
        invalid("old_viewer4", json!({"kind":"viewer_hello","schema_version":4,"nonce":"a".repeat(64),"owner":"01".repeat(32)}), None),
        invalid("unknown_field", json!({"kind":"viewer_attached","schema_version":5,"nonce":"a".repeat(64),"target":"extra"}), None),
        invalid("missing_owner", json!({"kind":"viewer_hello","schema_version":5,"nonce":"a".repeat(64)}), None),
        invalid("uppercase_nonce", json!({"kind":"viewer_attached","schema_version":5,"nonce":"A".repeat(64)}), None),
        invalid_raw("duplicate_nonce", format!(r#"{{"kind":"viewer_attached","schema_version":5,"nonce":"{}","nonce":"{}"}}"#, "a".repeat(64), "b".repeat(64)), None),
    ]);
    let mut parent_commands = Vec::new();
    for (name, command) in [
        (
            "initialize_development",
            ParentCommand::Initialize {
                native_clipboard: false,
                channel: Channel::Development,
            },
        ),
        (
            "initialize_release",
            ParentCommand::Initialize {
                native_clipboard: false,
                channel: Channel::Release,
            },
        ),
        (
            "window_ready",
            ParentCommand::WindowReady { attempt, window },
        ),
        ("first_frame", ParentCommand::FirstFrame { attempt, window }),
        (
            "accept_ownership",
            ParentCommand::AcceptOwnership {
                attempt,
                window,
                transfer,
                reconnect_for_secs: None,
            },
        ),
        (
            "window_closed",
            ParentCommand::WindowClosed { attempt, window },
        ),
        ("shutdown", ParentCommand::Shutdown {}),
    ] {
        let mut bytes = Vec::new();
        write_parent_command(&mut bytes, &command).unwrap();
        parent_commands.push(item(name, bytes, 6));
    }
    for (name, input) in [
        (
            "offer",
            WindowInput::Offer {
                sdp: "v=0\r\n".into(),
            },
        ),
        (
            "ice",
            WindowInput::Ice {
                mid: "0".into(),
                mline: 0,
                candidate: "candidate:synthetic".into(),
            },
        ),
        ("media_state", WindowInput::MediaState { connected: true }),
        (
            "clipboard_send",
            WindowInput::ClipboardStart {
                direction: ClipboardDirection::Send,
            },
        ),
        (
            "clipboard_receive",
            WindowInput::ClipboardStart {
                direction: ClipboardDirection::Receive,
            },
        ),
        ("clipboard_cancel", WindowInput::ClipboardCancel {}),
        ("clipboard_setup", WindowInput::ClipboardSetup {}),
        ("disconnect", WindowInput::Disconnect {}),
        ("connection_lost", WindowInput::ConnectionLost {}),
    ] {
        let mut bytes = Vec::new();
        write_parent_command(
            &mut bytes,
            &ParentCommand::WindowInput {
                attempt,
                window,
                input,
            },
        )
        .unwrap();
        parent_commands.push(item(name, bytes, 6));
    }
    parent_commands.extend([
        invalid("zero_attempt", json!({"kind":"window_ready","attempt":{"owner":"01".repeat(32),"request":"02".repeat(32),"number":0},"window":window}), Some(1)),
        invalid("zero_renderer", json!({"kind":"window_ready","attempt":attempt,"window":{"window":"04".repeat(32),"renderer":0}}), Some(1)),
        invalid("unknown_input_field", json!({"kind":"window_input","attempt":attempt,"window":window,"input":{"kind":"disconnect","extra":true}}), Some(1)),
        invalid("negative_mline", json!({"kind":"window_input","attempt":attempt,"window":window,"input":{"kind":"ice","mid":"0","mline":-1,"candidate":"synthetic"}}), Some(1)),
        invalid_raw("duplicate_channel", r#"{"kind":"initialize","channel":"development","channel":"release"}"#.into(), Some(1)),
        invalid_raw("fractional_attempt", format!(r#"{{"kind":"window_ready","attempt":{{"owner":"{}","request":"{}","number":3.0}},"window":{{"window":"{}","renderer":5}}}}"#, "01".repeat(32), "02".repeat(32), "04".repeat(32)), Some(1)),
    ]);
    let mut parent_events = Vec::new();
    for (name, event) in [
        ("owner_ready", ParentEvent::OwnerReady { owner }),
        ("open_window", ParentEvent::OpenWindow { attempt, window }),
        (
            "offer_ownership",
            ParentEvent::OfferOwnership {
                attempt,
                window,
                transfer,
            },
        ),
        (
            "attempt_closed",
            ParentEvent::AttemptClosed {
                attempt,
                outcome: ViewerOutcome::IntentionalDisconnect,
                reason: None,
            },
        ),
        (
            "attempt_closed_refused",
            ParentEvent::AttemptClosed {
                attempt,
                outcome: ViewerOutcome::Fatal,
                reason: Some(EndReason::NotPermitted),
            },
        ),
        (
            "recovery_ended_refused",
            ParentEvent::RecoveryEnded {
                origin: attempt,
                outcome: ViewerOutcome::Fatal,
                reason: Some(EndReason::NotPermitted),
            },
        ),
        ("owner_closed", ParentEvent::OwnerClosed {}),
    ] {
        let mut bytes = Vec::new();
        write_parent_event(&mut bytes, &event).unwrap();
        parent_events.push(item(name, bytes, 6));
    }
    for (name, event) in [
        (
            "answer",
            WindowEvent::Answer {
                sdp: "v=0\r\n".into(),
            },
        ),
        (
            "ice",
            WindowEvent::Ice {
                mid: "0".into(),
                mline: 1,
                candidate: "candidate:synthetic".into(),
            },
        ),
        (
            "authenticated",
            WindowEvent::Authenticated {
                view_only_reason: None,
                host_platform: None,
            },
        ),
        ("closed", WindowEvent::Closed {}),
        ("bridge_started", WindowEvent::BridgeStarted {}),
        (
            "listening",
            WindowEvent::Listening {
                address: "192.0.2.1:49379".into(),
            },
        ),
        (
            "clipboard_state",
            WindowEvent::ClipboardState {
                busy: false,
                available: true,
            },
        ),
        (
            "clipboard_result",
            WindowEvent::ClipboardResult {
                id: "07".repeat(16),
                status: ClipboardStatus::Success,
                busy: false,
                available: true,
            },
        ),
        (
            "error",
            WindowEvent::Error {
                code: WindowError::HostBusy,
            },
        ),
        (
            "error_not_permitted",
            WindowEvent::Error {
                code: WindowError::NotPermitted,
            },
        ),
        ("reconnecting", WindowEvent::Reconnecting {}),
        (
            "attempt_ended",
            WindowEvent::AttemptEnded {
                outcome: ViewerOutcome::CleanupUncertain,
            },
        ),
    ] {
        let mut bytes = Vec::new();
        write_parent_event(
            &mut bytes,
            &ParentEvent::WindowEvent {
                attempt,
                window,
                event,
            },
        )
        .unwrap();
        parent_events.push(item(name, bytes, 6));
    }
    parent_events.extend([
        invalid("uppercase_owner", json!({"kind":"owner_ready","owner":"AB".repeat(32)}), Some(2)),
        invalid("unknown_nested_error", json!({"kind":"window_event","attempt":attempt,"window":window,"event":{"kind":"error","code":"raw_detail"}}), Some(2)),
        invalid("wrong_clipboard_id", json!({"kind":"window_event","attempt":attempt,"window":window,"event":{"kind":"clipboard_result","id":"07".repeat(15),"status":"success","busy":false,"available":true}}), Some(2)),
        invalid("unknown_end_reason", json!({"kind":"attempt_closed","attempt":attempt,"outcome":"fatal","reason":"raw_detail"}), Some(2)),
        invalid("null_end_reason", json!({"kind":"recovery_ended","origin":attempt,"outcome":"fatal","reason":null}), Some(2)),
        invalid_raw("duplicate_kind", r#"{"kind":"owner_closed","kind":"owner_closed"}"#.into(), Some(2)),
    ]);
    json!({"schema_version":1,"bootstrap":bootstrap,"parent_commands":parent_commands,"parent_events":parent_events})
}

/// The fixture holds the frames this build writes; a change to the wire has to change it too.
#[test]
fn shared_fixture_matches_actual_rust_encoding() {
    let value = generated();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/client-owner-conformance.json");
    if std::env::var_os("RDX_UPDATE_OWNER_CONFORMANCE").is_some() {
        std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap() + "\n").unwrap();
    }
    let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(saved, value, "regenerate with RDX_UPDATE_OWNER_CONFORMANCE=1 cargo test -p rdx-control --test owner_conformance");
}
