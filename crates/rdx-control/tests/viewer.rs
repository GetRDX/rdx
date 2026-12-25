use rdx_control::{
    viewer::{self, Message, Target},
    MAX_FRAME,
};
use serde_json::{json, Value};
use std::io::{self, Cursor};

fn cases() -> Vec<Value> {
    serde_json::from_str(
        &include_str!("fixtures/public-targets.json")
            .replace("{v4}", &std::net::Ipv4Addr::new(100, 64, 0, 1).to_string())
            .replace("{v6}", &["fd7a", "115c", "a1e0"].join(":"))
            .replace("{v6upper}", &["FD7A", "115C", "A1E0"].join(":")),
    )
    .unwrap()
}

fn frame(value: Value) -> Vec<u8> {
    let body = serde_json::to_vec(&value).unwrap();
    let mut bytes = (body.len() as u32).to_be_bytes().to_vec();
    bytes.extend(body);
    bytes
}

#[test]
fn shared_target_conformance_at_construction_and_owner_wire_boundaries() {
    use rdx_control::client_owner::{wire, RequestId, RequestMode};
    for case in cases() {
        let valid = case["valid"].as_bool().unwrap();
        let parsed = serde_json::from_value::<Target>(case["target"].clone());
        assert_eq!(
            parsed
                .as_ref()
                .is_ok_and(|target| target.validate().is_ok()),
            valid,
            "{}",
            case["name"]
        );
        let json = json!({"kind":"open","request":"a".repeat(64),"mode":"direct","target":{"kind":"tailscale","target":case["target"],"expected_instance":null}});
        let body = serde_json::to_vec(&json).unwrap();
        let mut bytes = ((body.len() + 2) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(&[wire::PROTOCOL, 3]);
        bytes.extend_from_slice(&body);
        assert_eq!(
            wire::read_terminal_command(&mut Cursor::new(bytes)).is_ok(),
            valid,
            "{}",
            case["name"]
        );
        if let Ok(target) = parsed {
            let mut bytes = Vec::new();
            assert_eq!(
                wire::write_terminal_command(
                    &mut bytes,
                    &wire::TerminalCommand::Open {
                        request: RequestId::from_bytes([1; 32]),
                        mode: RequestMode::Direct,
                        target: wire::Target::Tailscale {
                            target,
                            expected_instance: None
                        },
                        detail: None,
                        display: None,
                        app: None,
                    }
                )
                .is_ok(),
                valid,
                "{}",
                case["name"]
            );
        }
    }
}

#[test]
fn host_and_viewer_envelopes_cannot_cross_protocols() {
    assert_eq!(rdx_control::CONTROL_PROTOCOL, 4);
    assert_eq!(viewer::CONTROL_PROTOCOL, 5);
    let mut host = Vec::new();
    rdx_control::write(
        &mut host,
        rdx_control::Message::HostTransferred {
            instance: "a".repeat(64).parse().unwrap(),
        },
    )
    .unwrap();
    assert!(viewer::read(&mut Cursor::new(host.clone())).is_err());
    assert!(rdx_control::read(&mut Cursor::new(host)).is_ok());
    let mut viewer = Vec::new();
    viewer::write(
        &mut viewer,
        Message::ViewerAttached {
            nonce: "a".repeat(64),
        },
    )
    .unwrap();
    assert!(rdx_control::read(&mut Cursor::new(viewer.clone())).is_err());
    assert!(viewer::read(&mut Cursor::new(viewer)).is_ok());
    for version in [3, 4, 5] {
        assert!(rdx_control::read(&mut Cursor::new(frame(
            json!({"schema_version":version,"kind":"viewer_hello","nonce":"a".repeat(64)})
        )))
        .is_err());
        assert!(viewer::read(&mut Cursor::new(frame(
            json!({"schema_version":version,"kind":"inspect"})
        )))
        .is_err());
    }
}

#[test]
fn viewer_rejects_old_schema_unknown_fields_and_oversized_frames() {
    for value in [
        json!({"schema_version":3,"kind":"viewer_hello","nonce":"a".repeat(64)}),
        json!({"schema_version":5,"kind":"viewer_hello","nonce":"a".repeat(64),"owner":"b".repeat(64),"unknown":true}),
    ] {
        assert!(viewer::read(&mut Cursor::new(frame(value))).is_err());
    }
    let mut bytes = Cursor::new(((MAX_FRAME + 1) as u32).to_be_bytes());
    assert_eq!(
        viewer::read(&mut bytes).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(bytes.position(), 4);
}

#[cfg(unix)]
#[test]
fn viewer_socket_transfer_reads_buffered_reply_after_close() {
    use std::{os::unix::net::UnixStream, time::Duration};
    let (mut reader, mut writer) = UnixStream::pair().unwrap();
    rdx_control::socket_timeout(&reader, Duration::from_secs(1)).unwrap();
    let nonce = "a".repeat(64);
    viewer::write(
        &mut writer,
        Message::ViewerAttached {
            nonce: nonce.clone(),
        },
    )
    .unwrap();
    drop(writer);
    assert!(
        matches!(viewer::read_socket(&mut reader, Duration::from_secs(1)).unwrap(), Message::ViewerAttached { nonce: actual } if actual == nonce)
    );
    assert_eq!(
        viewer::read_socket(&mut reader, Duration::from_secs(1))
            .unwrap_err()
            .kind(),
        io::ErrorKind::UnexpectedEof
    );
}

#[cfg(unix)]
#[test]
fn viewer_socket_partial_frame_has_one_deadline() {
    use std::{
        io::Write,
        os::unix::net::UnixStream,
        time::{Duration, Instant},
    };
    let (mut reader, mut writer) = UnixStream::pair().unwrap();
    writer.write_all(&100u32.to_be_bytes()).unwrap();
    let started = Instant::now();
    assert!(matches!(
        viewer::read_socket(&mut reader, Duration::from_millis(30))
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn bootstrap_requires_exact_nonce_owner_schema_and_fields() {
    use rdx_control::client_owner::OwnerInstance;
    for message in [
        Message::ViewerHello {
            nonce: "a".repeat(64),
            owner: OwnerInstance::from_bytes([2; 32]),
        },
        Message::ViewerAttached {
            nonce: "b".repeat(64),
        },
    ] {
        let mut bytes = Vec::new();
        viewer::write(&mut bytes, message).unwrap();
        assert!(viewer::read(&mut Cursor::new(bytes)).is_ok());
    }
    for nonce in ["a".repeat(63), "A".repeat(64), "g".repeat(64)] {
        let mut bytes = Vec::new();
        assert!(viewer::write(&mut bytes, Message::ViewerAttached { nonce }).is_err());
        assert!(bytes.is_empty());
    }
    for raw in [
        format!(
            r#"{{"schema_version":5,"kind":"viewer_hello","nonce":"{}","owner":"{}","owner":"{}"}}"#,
            "a".repeat(64),
            "b".repeat(64),
            "c".repeat(64)
        ),
        format!(
            r#"{{"schema_version":5,"schema_version":5,"kind":"viewer_attached","nonce":"{}"}}"#,
            "a".repeat(64)
        ),
        format!(
            r#"{{"schema_version":5,"kind":"viewer_attached","nonce":"{}","nonce":"{}"}}"#,
            "a".repeat(64),
            "b".repeat(64)
        ),
    ] {
        let mut bytes = (raw.len() as u32).to_be_bytes().to_vec();
        bytes.extend(raw.as_bytes());
        assert!(viewer::read(&mut Cursor::new(bytes)).is_err());
    }
    for value in [
        json!({"schema_version":4,"kind":"viewer_hello","nonce":"a".repeat(64),"owner":"b".repeat(64)}),
        json!({"schema_version":5,"kind":"viewer_hello","nonce":"a".repeat(64)}),
        json!({"schema_version":5,"kind":"viewer_hello","nonce":"a".repeat(64),"owner":"B".repeat(64)}),
        json!({"schema_version":5,"kind":"viewer_target","nonce":"a".repeat(64),"target":{"kind":"literal","address":"192.0.2.1:49379"}}),
        json!({"schema_version":5,"kind":"transferred","nonce":"a".repeat(64)}),
    ] {
        assert!(viewer::read(&mut Cursor::new(frame(value))).is_err());
    }
}
