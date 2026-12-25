use super::*;
use crate::client_owner::*;
use crate::{HostSnapshot, ViewerOutcome};
use std::io::{self, Cursor, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

fn synthetic_route(octets: [u8; 4], port: u16) -> String {
    SocketAddrV4::new(Ipv4Addr::from(octets), port).to_string()
}
use zeroize::Zeroizing;

fn key() -> AttemptKey {
    AttemptKey {
        owner: OwnerInstance::from_bytes([1; 32]),
        request: RequestId::from_bytes([2; 32]),
        number: AttemptNumber(3),
    }
}
fn window() -> WindowBinding {
    WindowBinding {
        window: WindowId::from_bytes([4; 32]),
        renderer: RendererEpoch(5),
    }
}

fn transfer() -> TransferKey {
    TransferKey {
        owner: key().owner,
        attempt: key(),
        transfer: TransferId::from_bytes([6; 32]),
    }
}
fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = ((payload.len() + 2) as u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(&[if tag <= 2 { PARENT_PROTOCOL } else { PROTOCOL }, tag]);
    bytes.extend_from_slice(payload);
    bytes
}
fn parent_roundtrip(value: &ParentCommand) {
    let mut bytes = Vec::new();
    write_parent_command(&mut bytes, value).unwrap();
    let actual = read_parent_command(&mut Cursor::new(bytes)).unwrap();
    assert_eq!(
        serde_json::to_value(&actual).unwrap(),
        serde_json::to_value(value).unwrap()
    );
}
fn command_roundtrip(value: &TerminalCommand) {
    let mut bytes = Vec::new();
    write_terminal_command(&mut bytes, value).unwrap();
    let actual = read_terminal_command(&mut Cursor::new(bytes)).unwrap();
    assert_eq!(actual.json().unwrap(), value.json().unwrap());
}
fn event_roundtrip(value: &TerminalEvent) {
    let mut bytes = Vec::new();
    write_terminal_event(&mut bytes, value).unwrap();
    let actual = read_terminal_event(&mut Cursor::new(bytes)).unwrap();
    assert_eq!(actual.json().unwrap(), value.json().unwrap());
}

#[test]
fn parent_commands_roundtrip_with_exact_window_and_attempt_binding() {
    for command in [
        ParentCommand::Initialize {
            native_clipboard: false,
            channel: Channel::Development,
        },
        ParentCommand::Initialize {
            native_clipboard: false,
            channel: Channel::Release,
        },
        ParentCommand::WindowReady {
            attempt: key(),
            window: window(),
        },
        ParentCommand::FirstFrame {
            attempt: key(),
            window: window(),
        },
        ParentCommand::AcceptOwnership {
            attempt: key(),
            window: window(),
            transfer: transfer().transfer,
            reconnect_for_secs: None,
        },
        ParentCommand::AcceptOwnership {
            attempt: key(),
            window: window(),
            transfer: transfer().transfer,
            reconnect_for_secs: Some(0),
        },
        ParentCommand::WindowClosed {
            attempt: key(),
            window: window(),
        },
        ParentCommand::CancelRecovery { origin: key() },
        ParentCommand::AbortRecovery { origin: key() },
        ParentCommand::Shutdown {},
    ] {
        parent_roundtrip(&command);
    }
    for input in [
        WindowInput::Offer {
            sdp: "v=0\r\n".into(),
        },
        WindowInput::Ice {
            mid: "0".into(),
            mline: 0,
            candidate: "candidate:x".into(),
        },
        WindowInput::MediaState { connected: true },
        WindowInput::ClipboardStart {
            direction: ClipboardDirection::Send,
        },
        WindowInput::ClipboardStart {
            direction: ClipboardDirection::Receive,
        },
        WindowInput::ClipboardCancel {},
        WindowInput::ClipboardSetup {},
        WindowInput::Disconnect {},
        WindowInput::ConnectionLost {},
    ] {
        parent_roundtrip(&ParentCommand::WindowInput {
            attempt: key(),
            window: window(),
            input,
        });
    }
}

#[test]
fn parent_events_and_existing_renderer_events_roundtrip() {
    for event in [
        WindowEvent::Answer {
            sdp: "v=0\r\n".into(),
        },
        WindowEvent::Ice {
            mid: "".into(),
            mline: 1,
            candidate: "candidate:x".into(),
        },
        WindowEvent::Authenticated {
            view_only_reason: None,
            host_platform: None,
        },
        WindowEvent::Authenticated {
            view_only_reason: Some(ViewOnlyReason::SameDevice),
            host_platform: None,
        },
        WindowEvent::Authenticated {
            view_only_reason: None,
            host_platform: Some(HostPlatform::Macos),
        },
        WindowEvent::Closed {},
        WindowEvent::BridgeStarted {},
        WindowEvent::Listening {
            address: "192.0.2.1:49379".into(),
        },
        WindowEvent::ClipboardState {
            busy: false,
            available: true,
        },
        WindowEvent::ClipboardResult {
            id: "01".repeat(16),
            status: ClipboardStatus::Success,
            busy: false,
            available: true,
        },
        WindowEvent::Error {
            code: WindowError::HostBusy,
        },
        WindowEvent::Reconnecting {},
        WindowEvent::AttemptEnded {
            outcome: ViewerOutcome::RemoteEnded,
        },
    ] {
        let renderer = event.to_renderer_json().unwrap();
        let restored = WindowEvent::from_renderer_json(renderer.clone()).unwrap();
        assert_eq!(restored.to_renderer_json().unwrap(), renderer);
        let parent = ParentEvent::WindowEvent {
            attempt: key(),
            window: window(),
            event,
        };
        let mut bytes = Vec::new();
        write_parent_event(&mut bytes, &parent).unwrap();
        let actual = read_parent_event(&mut Cursor::new(bytes)).unwrap();
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(parent).unwrap()
        );
    }
    for event in [
        ParentEvent::OwnerReady { owner: key().owner },
        ParentEvent::OpenWindow {
            attempt: key(),
            window: window(),
        },
        ParentEvent::OfferOwnership {
            attempt: key(),
            window: window(),
            transfer: transfer().transfer,
        },
        ParentEvent::AttemptClosed {
            attempt: key(),
            outcome: ViewerOutcome::CleanupUncertain,
            reason: None,
        },
        ParentEvent::RecoveryWaiting {
            origin: key(),
            attempt: AttemptKey {
                number: AttemptNumber(7),
                ..key()
            },
        },
        ParentEvent::RecoveryEnded {
            origin: key(),
            outcome: ViewerOutcome::ConnectionLost,
            reason: None,
        },
        ParentEvent::OwnerClosed {},
    ] {
        let mut bytes = Vec::new();
        write_parent_event(&mut bytes, &event).unwrap();
        let actual = read_parent_event(&mut Cursor::new(bytes)).unwrap();
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(event).unwrap()
        );
    }
}

#[test]
fn authenticated_view_only_reason_has_exact_wire_shape() {
    let plain = WindowEvent::Authenticated {
        view_only_reason: None,
        host_platform: None,
    };
    let same_device = WindowEvent::Authenticated {
        view_only_reason: Some(ViewOnlyReason::SameDevice),
        host_platform: None,
    };
    assert_eq!(
        plain.to_renderer_json().unwrap(),
        serde_json::json!({"schema_version":1,"kind":"authenticated"})
    );
    assert_eq!(
        same_device.to_renderer_json().unwrap(),
        serde_json::json!({"schema_version":1,"kind":"authenticated","view_only_reason":"same_device"})
    );
    assert!(serde_json::from_value::<WindowEvent>(
        serde_json::json!({"kind":"authenticated","view_only_reason":null})
    )
    .is_err());
}

#[test]
fn authenticated_host_platform_is_optional_and_exact() {
    for (platform, wire) in [
        (HostPlatform::Macos, "macos"),
        (HostPlatform::Windows, "windows"),
        (HostPlatform::Linux, "linux"),
    ] {
        let event = WindowEvent::Authenticated {
            view_only_reason: Some(ViewOnlyReason::SameDevice),
            host_platform: Some(platform),
        };
        let json = serde_json::json!({"schema_version":1,"kind":"authenticated","view_only_reason":"same_device","host_platform":wire});
        assert_eq!(event.to_renderer_json().unwrap(), json);
        assert!(matches!(
            WindowEvent::from_renderer_json(json).unwrap(),
            WindowEvent::Authenticated { host_platform: Some(parsed), .. } if parsed == platform
        ));
    }
    for host_platform in [
        serde_json::Value::Null,
        serde_json::json!("macOS"),
        serde_json::json!("ios"),
        serde_json::json!(1),
    ] {
        assert!(WindowEvent::from_renderer_json(
            serde_json::json!({"schema_version":1,"kind":"authenticated","host_platform":host_platform})
        )
        .is_err());
    }
}

#[test]
fn terminal_nonsecret_commands_roundtrip() {
    for command in [
        TerminalCommand::Open {
            request: key().request,
            mode: RequestMode::Direct,
            target: Target::Lan {
                route: synthetic_route([192, 168, 1, 2], 49379),
                saved: Some([7; 16]),
                expected_instance: None,
            },
            detail: None,
            display: None,
            app: None,
        },
        TerminalCommand::Open {
            request: key().request,
            mode: RequestMode::Managed,
            target: Target::Tailscale {
                target: crate::viewer::Target::Literal {
                    address: synthetic_route([100, 64, 0, 1], 49379),
                },
                expected_instance: Some("a".repeat(64).parse().unwrap()),
            },
            detail: Some(AttemptDetail::Steps),
            display: None,
            app: None,
        },
        TerminalCommand::Renew {
            attempt: key(),
            sequence: 1,
        },
        TerminalCommand::Release {
            attempt: key(),
            transfer: transfer().transfer,
        },
        TerminalCommand::TransferStatus { key: transfer() },
        TerminalCommand::Cancel { attempt: key() },
        TerminalCommand::List { after: None },
        TerminalCommand::List {
            after: Some([8; 16]),
        },
        TerminalCommand::DiscoverStart {
            mode: None,
            detail: None,
            list: None,
        },
        TerminalCommand::DiscoverStart {
            mode: Some(DiscoveryMode::Browse),
            detail: Some(AttemptDetail::Steps),
            list: Some(ListDetail::Explained),
        },
        TerminalCommand::DiscoverPoll {
            watch: WatchId::from_bytes([2; 32]),
        },
        TerminalCommand::DiscoverStop {
            watch: WatchId::from_bytes([2; 32]),
        },
        TerminalCommand::DiscoverDismiss {
            watch: WatchId::from_bytes([2; 32]),
            selection: SelectionId::from_bytes([3; 32]),
        },
        TerminalCommand::OpenObserved {
            watch: WatchId::from_bytes([2; 32]),
            selection: SelectionId::from_bytes([3; 32]),
            request: key().request,
        },
        TerminalCommand::Retry { attempt: key() },
    ] {
        command_roundtrip(&command);
    }
}

/// The app's one word of its own reaches a CLI as `direct_unavailable`, the spelling the CLI
/// ends a join on, and reads back as the same code.
#[test]
fn the_apps_direct_unavailable_is_spelled_as_the_cli_reads_it_and_reads_back() {
    let event = TerminalEvent::Error {
        code: ErrorCode::DirectUnavailable,
    };
    let mut bytes = Vec::new();
    write_terminal_event(&mut bytes, &event).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains(r#""code":"direct_unavailable""#), "{text}");
    let read = read_terminal_event(&mut Cursor::new(bytes)).unwrap();
    assert!(matches!(
        read,
        TerminalEvent::Error {
            code: ErrorCode::DirectUnavailable
        }
    ));
}

#[test]
fn terminal_nonsecret_events_roundtrip() {
    for event in [
        TerminalEvent::Hello { owner: key().owner },
        TerminalEvent::Bound {
            owner: key().owner,
            attempt: key(),
        },
        TerminalEvent::NeedCode {
            attempt: key(),
            prompt: PromptId::from_bytes([9; 32]),
            expires_in_ms: 30000,
        },
        TerminalEvent::Progress {
            attempt: key(),
            phase: AttemptPhase::Negotiating,
        },
        TerminalEvent::Step {
            attempt: key(),
            step: AttemptStep::OfferSent,
        },
        TerminalEvent::Transferred { key: transfer() },
        TerminalEvent::TransferResult {
            key: transfer(),
            result: HistoricalResult::NotCommitted,
        },
        TerminalEvent::Ended {
            attempt: key(),
            outcome: ViewerOutcome::Fatal,
        },
        TerminalEvent::Error {
            code: ErrorCode::Unavailable,
        },
        TerminalEvent::Devices {
            devices: Vec::new(),
            next: None,
            partial: true,
        },
        TerminalEvent::DiscoverySnapshot {
            watch: WatchId::from_bytes([1; 32]),
            rows: Vec::new(),
            partial: false,
            cause: None,
            local_network: None,
        },
        TerminalEvent::DiscoverySnapshot {
            watch: WatchId::from_bytes([1; 32]),
            rows: vec![discovery_row(4, "Synthetic host", Some([5; 16]))],
            partial: false,
            cause: None,
            local_network: None,
        },
        TerminalEvent::DiscoverySnapshot {
            watch: WatchId::from_bytes([1; 32]),
            rows: Vec::new(),
            partial: true,
            cause: Some(DiscoveryCause::LocalNetworkDenied),
            local_network: None,
        },
    ] {
        event_roundtrip(&event);
    }
}

fn discovery_row(index: u8, name: &str, saved: Option<[u8; 16]>) -> DiscoveryRow {
    DiscoveryRow {
        selection: SelectionId::from_bytes([index; 32]),
        name: name.into(),
        trust: DiscoveryTrust::Saved,
        saved,
    }
}

fn text(json: io::Result<Vec<u8>>) -> String {
    String::from_utf8(json.unwrap()).unwrap()
}

/// An installed owner or terminal from before browse mode, or from before a terminal could ask
/// for an attempt's steps, decodes strictly, so what it is sent and what it sends must not
/// change by a byte.
#[test]
fn discovery_without_browse_or_detail_keeps_its_bytes_and_each_adds_only_its_own_fields() {
    let list = None;
    let start = |mode, detail| text(TerminalCommand::DiscoverStart { mode, detail, list }.json());
    let (browse, steps) = (Some(DiscoveryMode::Browse), Some(AttemptDetail::Steps));
    assert_eq!(start(None, None), r#"{"kind":"discover_start"}"#);
    assert_eq!(
        start(browse, None),
        r#"{"kind":"discover_start","mode":"browse"}"#
    );
    assert_eq!(
        start(browse, steps),
        r#"{"kind":"discover_start","mode":"browse","detail":"steps"}"#
    );
    assert_eq!(
        start(None, steps),
        r#"{"kind":"discover_start","detail":"steps"}"#
    );
    let row = |saved| serde_json::to_string(&discovery_row(3, "Synthetic host", saved)).unwrap();
    let selection = "03".repeat(32);
    assert_eq!(
        row(None),
        format!(r#"{{"selection":"{selection}","name":"Synthetic host","trust":"saved"}}"#)
    );
    assert_eq!(
        row(Some([5; 16])),
        format!(
            r#"{{"selection":"{selection}","name":"Synthetic host","trust":"saved","saved":"{}"}}"#,
            "05".repeat(16)
        )
    );
}

/// The two opens a terminal sends: `rdx join`'s, and the one the terminal interface manages.
fn opens(detail: Option<AttemptDetail>) -> [TerminalCommand; 2] {
    let direct = TerminalCommand::Open {
        request: key().request,
        mode: RequestMode::Direct,
        target: Target::Lan {
            route: synthetic_route([192, 168, 1, 2], 49379),
            saved: Some([7; 16]),
            expected_instance: None,
        },
        detail,
        display: None,
        app: None,
    };
    let managed = TerminalCommand::Open {
        request: key().request,
        mode: RequestMode::Managed,
        target: Target::Tailscale {
            target: crate::viewer::Target::Literal {
                address: synthetic_route([100, 64, 0, 1], 49379),
            },
            expected_instance: Some("a".repeat(64).parse().unwrap()),
        },
        detail,
        display: None,
        app: None,
    };
    [direct, managed]
}

/// `rdx join` and every terminal from before the addition send an open without `detail`, to
/// owners that decode strictly.
#[test]
fn an_open_without_detail_keeps_its_bytes_and_one_with_it_adds_only_that_field() {
    let request = "02".repeat(32);
    let lan = format!(
        r#"{{"kind":"open","request":"{request}","mode":"direct","target":{{"kind":"lan","route":"{}","saved":"{}","expected_instance":null}}}}"#,
        synthetic_route([192, 168, 1, 2], 49379),
        "07".repeat(16)
    );
    let tailscale = format!(
        r#"{{"kind":"open","request":"{request}","mode":"managed","target":{{"kind":"tailscale","target":{{"kind":"literal","address":"{}"}},"expected_instance":"{}"}}}}"#,
        synthetic_route([100, 64, 0, 1], 49379),
        "a".repeat(64)
    );
    let plain = opens(None).map(|open| text(open.json()));
    assert_eq!(plain, [lan, tailscale]);
    let asked = opens(Some(AttemptDetail::Steps)).map(|open| text(open.json()));
    for (asked, plain) in asked.iter().zip(&plain) {
        let body = plain.strip_suffix('}').unwrap();
        assert_eq!(asked, &format!(r#"{body},"detail":"steps"}}"#));
        let read = read_terminal_command(&mut Cursor::new(frame(3, asked.as_bytes()))).unwrap();
        let steps = Some(AttemptDetail::Steps);
        assert!(matches!(read, TerminalCommand::Open { detail, .. } if detail == steps));
    }
}

/// `rdx join --display <n>` adds only its field to the open it sends, a place from 1 to 16 in
/// the host's first list. A window of its own is the only open that names a display: a
/// managed one, whose window the terminal keeps, never does.
#[test]
fn an_open_names_a_display_from_1_to_16_with_one_encoding_and_only_for_a_window_of_its_own() {
    let [direct, managed] = opens(None);
    let plain = text(direct.json());
    let body = plain.strip_suffix('}').unwrap();
    for display in [1u8, 2, 16] {
        let TerminalCommand::Open {
            request,
            mode,
            target,
            detail,
            ..
        } = &direct
        else {
            unreachable!()
        };
        let asked = TerminalCommand::Open {
            request: *request,
            mode: *mode,
            target: target.clone(),
            detail: *detail,
            display: Some(display),
            app: None,
        };
        let json = text(asked.json());
        assert_eq!(json, format!(r#"{body},"display":{display}}}"#));
        let read = read_terminal_command(&mut Cursor::new(frame(3, json.as_bytes()))).unwrap();
        let read_display = match read {
            TerminalCommand::Open { display, .. } => display,
            _ => panic!("not an open"),
        };
        assert_eq!(read_display, Some(display));
    }
    for field in [
        r#""display":0"#,
        r#""display":17"#,
        r#""display":255"#,
        r#""display":256"#,
        r#""display":-1"#,
        r#""display":2.0"#,
        r#""display":"2""#,
        r#""display":null"#,
    ] {
        let payload = format!("{body},{field}}}");
        let read = read_terminal_command(&mut Cursor::new(frame(3, payload.as_bytes())));
        assert!(read.is_err(), "{field}");
    }
    let managed_body = text(managed.json());
    let managed_body = managed_body.strip_suffix('}').unwrap();
    let payload = format!(r#"{managed_body},"display":2}}"#);
    let read = read_terminal_command(&mut Cursor::new(frame(3, payload.as_bytes())));
    assert!(read.is_err(), "a managed open named a display");
    let TerminalCommand::Open {
        request,
        mode,
        target,
        ..
    } = managed
    else {
        unreachable!()
    };
    for (mode, display) in [
        (mode, 2),
        (RequestMode::Direct, 0),
        (RequestMode::Direct, 17),
    ] {
        let open = TerminalCommand::Open {
            request,
            mode,
            target: target.clone(),
            detail: None,
            display: Some(display),
            app: None,
        };
        let mut bytes = Vec::new();
        let written = write_terminal_command(&mut bytes, &open);
        assert!(written.is_err(), "{mode:?} {display}");
    }
}

/// `rdx stream` adds only an `app` field to the open it sends: a bundle identifier, for a
/// window of its own that names no display. A terminal from before it sends none, and an owner
/// from before it refuses the field.
#[test]
fn an_open_names_an_app_by_bundle_identifier_only_for_a_window_of_its_own() {
    let [direct, managed] = opens(None);
    let plain = text(direct.json());
    let body = plain.strip_suffix('}').unwrap();
    let with_app = |open: &TerminalCommand, app: &str, display| match open {
        TerminalCommand::Open {
            request,
            mode,
            target,
            detail,
            ..
        } => TerminalCommand::Open {
            request: *request,
            mode: *mode,
            target: target.clone(),
            detail: *detail,
            display,
            app: Some(app.to_owned()),
        },
        _ => unreachable!(),
    };
    let asked = with_app(&direct, "com.apple.TextEdit", None);
    let json = text(asked.json());
    assert_eq!(json, format!(r#"{body},"app":"com.apple.TextEdit"}}"#));
    let read = read_terminal_command(&mut Cursor::new(frame(3, json.as_bytes()))).unwrap();
    assert!(
        matches!(read, TerminalCommand::Open { app: Some(app), .. } if app == "com.apple.TextEdit")
    );
    let long = "a".repeat(256);
    for field in [
        r#""app":"""#.to_owned(),
        r#""app":"com.example.a b""#.to_owned(),
        r#""app":"com.example/../x""#.to_owned(),
        r#""app":"Caf\u00e9""#.to_owned(),
        format!(r#""app":"{long}""#),
        r#""app":null"#.to_owned(),
        r#""app":7"#.to_owned(),
        r#""app":"com.apple.TextEdit","display":2"#.to_owned(),
    ] {
        let payload = format!("{body},{field}}}");
        let read = read_terminal_command(&mut Cursor::new(frame(3, payload.as_bytes())));
        assert!(read.is_err(), "{field}");
    }
    for open in [
        with_app(&managed, "com.apple.TextEdit", None),
        with_app(&direct, "com.apple.TextEdit", Some(2)),
        with_app(&direct, "Text Edit", None),
    ] {
        let mut bytes = Vec::new();
        assert!(write_terminal_command(&mut bytes, &open).is_err());
    }
}

#[test]
fn detail_has_one_encoding_on_a_discovery_start_and_on_an_open() {
    let open = text(opens(None)[0].json());
    let open = open.strip_suffix('}').unwrap();
    for field in [
        r#""detail":null"#,
        r#""detail":"phases""#,
        r#""detail":["steps"]"#,
        r#""detail":"steps","x":1"#,
    ] {
        for body in [r#"{"kind":"discover_start""#, open] {
            let payload = format!("{body},{field}}}");
            let read = read_terminal_command(&mut Cursor::new(frame(3, payload.as_bytes())));
            assert!(read.is_err(), "{field}");
        }
    }
}

fn step_json(step: &str) -> String {
    format!(
        r#"{{"kind":"step","attempt":{{"owner":"{}","request":"{}","number":3}},"step":{step}}}"#,
        "01".repeat(32),
        "02".repeat(32)
    )
}

#[test]
fn a_step_has_its_exact_bytes_and_every_step_its_name() {
    for (step, name) in [
        (AttemptStep::OpeningPairingStore, "opening_pairing_store"),
        (
            AttemptStep::CheckingSavedPairings,
            "checking_saved_pairings",
        ),
        (AttemptStep::CheckingStatus, "checking_status"),
        (AttemptStep::RequestingDesktop, "requesting_desktop"),
        (AttemptStep::WindowLoaded, "window_loaded"),
        (AttemptStep::OfferSent, "offer_sent"),
        (AttemptStep::AnswerReceived, "answer_received"),
        (AttemptStep::MediaConnected, "media_connected"),
    ] {
        let attempt = key();
        let expected = step_json(&format!(r#""{name}""#));
        assert_eq!(text(TerminalEvent::Step { attempt, step }.json()), expected);
        let read = read_terminal_event(&mut Cursor::new(frame(4, expected.as_bytes())));
        assert!(matches!(
            read.unwrap(),
            TerminalEvent::Step { attempt, step: read } if attempt == key() && read == step
        ));
    }
}

/// A terminal that asked for steps meets an owner that knows more of them: the step it cannot
/// name must not end its connection, and it must never send such a step on.
#[test]
fn a_step_name_this_build_does_not_know_is_read_as_unknown_and_never_written() {
    let later = step_json(r#""codec_chosen""#);
    let read = read_terminal_event(&mut Cursor::new(frame(4, later.as_bytes())));
    let unknown = AttemptStep::Unknown;
    assert!(matches!(
        read.unwrap(),
        TerminalEvent::Step { attempt, step } if attempt == key() && step == unknown
    ));
    let mut bytes = Vec::new();
    let attempt = key();
    let event = TerminalEvent::Step {
        attempt,
        step: unknown,
    };
    assert!(write_terminal_event(&mut bytes, &event).is_err());
    assert!(bytes.is_empty());
    // Only the name is read loosely: the frame around it is as strict as every other.
    for payload in [
        step_json("7"),
        step_json("null"),
        step_json(r#""offer_sent","x":1"#),
        r#"{"kind":"step","step":"offer_sent"}"#.to_owned(),
    ] {
        let read = read_terminal_event(&mut Cursor::new(frame(4, payload.as_bytes())));
        assert!(read.is_err(), "{payload}");
    }
}

#[test]
fn discovery_mode_and_saved_handle_have_one_encoding_each() {
    for payload in [
        br#"{"kind":"discover_start","mode":null}"#.as_slice(),
        br#"{"kind":"discover_start","mode":"listen"}"#,
        br#"{"kind":"discover_start","mode":"everything"}"#,
        br#"{"kind":"discover_start","mode":"browse","x":1}"#,
    ] {
        assert!(read_terminal_command(&mut Cursor::new(frame(3, payload))).is_err());
    }
    let browse = frame(3, br#"{"kind":"discover_start","mode":"browse"}"#);
    assert!(matches!(
        read_terminal_command(&mut Cursor::new(browse)).unwrap(),
        TerminalCommand::DiscoverStart {
            mode: Some(DiscoveryMode::Browse),
            detail: None,
            list: None,
        }
    ));
    let row = format!(
        r#"{{"selection":"{}","name":"Synthetic host","trust":"saved","saved":null}}"#,
        "03".repeat(32)
    );
    assert!(serde_json::from_str::<DiscoveryRow>(&row).is_err());
}

/// A snapshot as JSON, by what follows its rows.
fn snapshot_json(tail: &str) -> String {
    let watch = "01".repeat(32);
    format!(r#"{{"kind":"discovery_snapshot","watch":"{watch}","rows":[],{tail}}}"#)
}

/// `rdx join --listen` and every terminal from before the addition never ask for an explained
/// list, and decode strictly: what they send and what they are sent must not change by a
/// byte, whatever the owner knows about why its list is incomplete.
#[test]
fn a_watch_that_did_not_ask_for_an_explained_list_keeps_its_bytes_and_asking_adds_only_its_own() {
    let (mode, detail) = (Some(DiscoveryMode::Browse), Some(AttemptDetail::Steps));
    let start = |list| text(TerminalCommand::DiscoverStart { mode, detail, list }.json());
    let plain = r#"{"kind":"discover_start","mode":"browse","detail":"steps"}"#;
    assert_eq!(start(None), plain);
    let asked = r#"{"kind":"discover_start","mode":"browse","detail":"steps","list":"explained"}"#;
    assert_eq!(start(Some(ListDetail::Explained)), asked);
    let read = read_terminal_command(&mut Cursor::new(frame(3, asked.as_bytes()))).unwrap();
    let explained = Some(ListDetail::Explained);
    assert!(matches!(read, TerminalCommand::DiscoverStart { list, .. } if list == explained));

    let watch = WatchId::from_bytes([1; 32]);
    let shot = |cause| {
        let (rows, partial) = (Vec::new(), true);
        let event = TerminalEvent::DiscoverySnapshot {
            watch,
            rows,
            partial,
            cause,
            local_network: None,
        };
        text(event.json())
    };
    assert_eq!(shot(None), snapshot_json(r#""partial":true"#));
    let denied = Some(DiscoveryCause::LocalNetworkDenied);
    let named = snapshot_json(r#""partial":true,"cause":"local_network_denied""#);
    assert_eq!(shot(denied), named);
    let read = read_terminal_event(&mut Cursor::new(frame(4, named.as_bytes()))).unwrap();
    assert!(matches!(read, TerminalEvent::DiscoverySnapshot { cause, .. } if cause == denied));

    let mut silent = discovery_row(3, "Synthetic host", Some([5; 16]));
    silent.trust = DiscoveryTrust::Silent;
    let expected = format!(
        r#"{{"selection":"{}","name":"Synthetic host","trust":"silent","saved":"{}"}}"#,
        "03".repeat(32),
        "05".repeat(16)
    );
    assert_eq!(serde_json::to_string(&silent).unwrap(), expected);
    // A host that matches no saved pairing and answered nothing is a silent row as well,
    // and that one has no `saved`: a terminal must not take every silent row for a paired
    // computer.
    silent.saved = None;
    let unpaired = format!(
        r#"{{"selection":"{}","name":"Synthetic host","trust":"silent"}}"#,
        "03".repeat(32)
    );
    assert_eq!(serde_json::to_string(&silent).unwrap(), unpaired);
    let (rows, partial, cause) = (vec![silent], false, None);
    let listed = TerminalEvent::DiscoverySnapshot {
        watch,
        rows,
        partial,
        cause,
        local_network: None,
    };
    let mut sent = Vec::new();
    write_terminal_event(&mut sent, &listed).unwrap();
    let read = read_terminal_event(&mut Cursor::new(sent)).unwrap();
    assert!(matches!(
        read,
        TerminalEvent::DiscoverySnapshot { rows, .. }
            if rows[0].trust == DiscoveryTrust::Silent && rows[0].saved.is_none()
    ));
}

/// A terminal that asked meets an owner that knows more causes: the one it cannot name must
/// not end its connection, and it still says that the list is incomplete.
#[test]
fn a_cause_this_build_does_not_know_is_read_as_unknown_and_never_written() {
    let read = |tail: &str| {
        let payload = snapshot_json(tail);
        read_terminal_event(&mut Cursor::new(frame(4, payload.as_bytes())))
    };
    let unknown = Some(DiscoveryCause::Unknown);
    assert!(matches!(
        read(r#""partial":true,"cause":"browser_restarting""#).unwrap(),
        TerminalEvent::DiscoverySnapshot { partial: true, cause, .. } if cause == unknown
    ));
    // Only the name is read loosely, and a whole list has no cause.
    for tail in [
        r#""partial":true,"cause":null"#,
        r#""partial":true,"cause":7"#,
        r#""partial":true,"cause":"local_network_denied","x":1"#,
        r#""partial":false,"cause":"local_network_denied""#,
    ] {
        assert!(read(tail).is_err(), "{tail}");
    }
    let event = TerminalEvent::DiscoverySnapshot {
        watch: WatchId::from_bytes([1; 32]),
        rows: Vec::new(),
        partial: true,
        cause: unknown,
        local_network: None,
    };
    let mut bytes = Vec::new();
    assert!(write_terminal_event(&mut bytes, &event).is_err());
    assert!(bytes.is_empty());
    for field in [
        r#""list":null"#,
        r#""list":"whole""#,
        r#""list":"explained","x":1"#,
    ] {
        let payload = format!(r#"{{"kind":"discover_start",{field}}}"#);
        let read = read_terminal_command(&mut Cursor::new(frame(3, payload.as_bytes())));
        assert!(read.is_err(), "{field}");
    }
}

/// A terminal that asks for a checked list is told what the viewer's Local Network check
/// found, on a whole list as on an incomplete one, and one that did not ask is told nothing:
/// a terminal from before decodes strictly. An answer this build cannot name is read as
/// unknown, never written, and only the name is read loosely.
#[test]
fn a_checked_list_adds_only_the_local_network_answer_and_an_unknown_one_is_never_written() {
    let (mode, detail) = (Some(DiscoveryMode::Browse), Some(AttemptDetail::Steps));
    let list = Some(ListDetail::Checked);
    let start = TerminalCommand::DiscoverStart { mode, detail, list };
    let asked = r#"{"kind":"discover_start","mode":"browse","detail":"steps","list":"checked"}"#;
    assert_eq!(text(start.json()), asked);
    let read = read_terminal_command(&mut Cursor::new(frame(3, asked.as_bytes()))).unwrap();
    assert!(matches!(read, TerminalCommand::DiscoverStart { list: l, .. } if l == list));

    let watch = WatchId::from_bytes([1; 32]);
    let shot = |partial, cause, local_network| TerminalEvent::DiscoverySnapshot {
        watch,
        rows: Vec::new(),
        partial,
        cause,
        local_network,
    };
    let denied = Some(DiscoveryCause::LocalNetworkDenied);
    for (answer, name) in [
        (LocalNetworkAnswer::Allowed, "allowed"),
        (LocalNetworkAnswer::Denied, "denied"),
        (LocalNetworkAnswer::Unanswered, "unanswered"),
    ] {
        let whole = snapshot_json(&format!(r#""partial":false,"local_network":"{name}""#));
        assert_eq!(text(shot(false, None, Some(answer)).json()), whole);
        let read = read_terminal_event(&mut Cursor::new(frame(4, whole.as_bytes()))).unwrap();
        let expected = Some(answer);
        assert!(matches!(
            read,
            TerminalEvent::DiscoverySnapshot { partial: false, cause: None, local_network, .. }
                if local_network == expected
        ));
        let tail =
            format!(r#""partial":true,"cause":"local_network_denied","local_network":"{name}""#);
        assert_eq!(
            text(shot(true, denied, Some(answer)).json()),
            snapshot_json(&tail)
        );
    }
    assert_eq!(
        text(shot(false, None, None).json()),
        snapshot_json(r#""partial":false"#)
    );

    let payload = snapshot_json(r#""partial":false,"local_network":"restricted""#);
    let read = read_terminal_event(&mut Cursor::new(frame(4, payload.as_bytes()))).unwrap();
    let unknown = Some(LocalNetworkAnswer::Unknown);
    assert!(matches!(
        read,
        TerminalEvent::DiscoverySnapshot { local_network, .. } if local_network == unknown
    ));
    let mut bytes = Vec::new();
    assert!(write_terminal_event(&mut bytes, &shot(false, None, unknown)).is_err());
    assert!(bytes.is_empty());
    for tail in [
        r#""partial":false,"local_network":null"#,
        r#""partial":false,"local_network":7"#,
        r#""partial":false,"local_network":"denied","x":1"#,
    ] {
        let payload = snapshot_json(tail);
        let read = read_terminal_event(&mut Cursor::new(frame(4, payload.as_bytes())));
        assert!(read.is_err(), "{tail}");
    }
}

#[test]
fn the_largest_browse_snapshot_fits_a_terminal_frame() {
    // A quote is the costliest name byte: JSON escapes it to two.
    let rows = (0..32)
        .map(|index| discovery_row(index, &"\"".repeat(128), Some([index; 16])))
        .collect();
    // The longest answer's name, on a whole list, where an answer may stand.
    let largest = TerminalEvent::DiscoverySnapshot {
        watch: WatchId::from_bytes([1; 32]),
        rows,
        partial: false,
        cause: None,
        local_network: Some(LocalNetworkAnswer::Unanswered),
    };
    let mut bytes = Vec::new();
    write_terminal_event(&mut bytes, &largest).unwrap();
    assert!(bytes.len() <= MAX_TERMINAL_FRAME + 4, "{}", bytes.len());
    assert!(read_terminal_event(&mut Cursor::new(bytes)).is_ok());
}

#[test]
fn secret_frames_have_exact_binary_layout_and_roundtrip_without_json() {
    let code = TerminalCommand::Code {
        attempt: key(),
        prompt: PromptId::from_bytes([9; 32]),
        code: PairingCode::parse(b"23456789").unwrap(),
    };
    let mut bytes = Zeroizing::new(Vec::new());
    write_terminal_command(&mut *bytes, &code).unwrap();
    assert_eq!(bytes.len(), 4 + 2 + 112);
    assert_eq!(&bytes[4..6], &[PROTOCOL, 17]);
    assert_eq!(&bytes[110..], b"23456789");
    let decoded = read_terminal_command(&mut Cursor::new(bytes.as_slice())).unwrap();
    let TerminalCommand::Code {
        attempt,
        prompt,
        code,
    } = decoded
    else {
        panic!("wrong secret variant")
    };
    assert_eq!(attempt, key());
    assert_eq!(prompt, PromptId::from_bytes([9; 32]));
    assert_eq!(code.as_bytes(), b"23456789");

    let query = TerminalCommand::ResultQuery {
        key: transfer(),
        token: ResultToken::parse(&[10; 32]).unwrap(),
    };
    bytes.clear();
    write_terminal_command(&mut *bytes, &query).unwrap();
    assert_eq!(bytes.len(), 4 + 2 + 168);
    assert_eq!(&bytes[4..6], &[PROTOCOL, 18]);
    let decoded = read_terminal_command(&mut Cursor::new(bytes.as_slice())).unwrap();
    let TerminalCommand::ResultQuery { key: actual, token } = decoded else {
        panic!("wrong secret variant")
    };
    assert_eq!(actual, transfer());
    assert_eq!(token.as_bytes(), &[10; 32]);

    let ready = TerminalEvent::ReadyToTransfer {
        key: transfer(),
        token: ResultToken::parse(&[11; 32]).unwrap(),
        release_in_ms: 15000,
    };
    bytes.clear();
    write_terminal_event(&mut *bytes, &ready).unwrap();
    assert_eq!(bytes.len(), 4 + 2 + 176);
    assert_eq!(&bytes[4..6], &[PROTOCOL, 19]);
    let decoded = read_terminal_event(&mut Cursor::new(bytes.as_slice())).unwrap();
    let TerminalEvent::ReadyToTransfer {
        key: actual,
        token,
        release_in_ms,
    } = decoded
    else {
        panic!("wrong secret variant")
    };
    assert_eq!(actual, transfer());
    assert_eq!(token.as_bytes(), &[11; 32]);
    assert_eq!(release_in_ms, 15000);
}

#[test]
fn pairing_code_is_exact_canonical_ascii() {
    for bytes in [
        b"".as_slice(),
        b"2345678",
        b"234567890",
        b"12345678",
        b"2345678O",
        b"2345678I",
        b"abcdefgh",
        b"2345678\n",
    ] {
        assert!(PairingCode::parse(bytes).is_err());
    }
    assert!(PairingCode::parse(b"ABCDWXYZ").is_ok());
}

#[test]
fn channel_and_direction_tags_are_rejected_before_payload_read() {
    for (tag, parent_command, parent_event, terminal_command, terminal_event) in [
        (1, true, false, false, false),
        (2, false, true, false, false),
        (3, false, false, true, false),
        (4, false, false, false, true),
        (17, false, false, true, false),
        (18, false, false, true, false),
        (19, false, false, false, true),
        (20, false, false, false, cfg!(feature = "agent-mcp")),
        (255, false, false, false, false),
    ] {
        for (reader, permitted) in [
            (0, parent_command),
            (1, parent_event),
            (2, terminal_command),
            (3, terminal_event),
        ] {
            if permitted {
                continue;
            }
            let mut bytes = Cursor::new(frame(tag, b"unread payload"));
            let error = match reader {
                0 => read_parent_command(&mut bytes).err(),
                1 => read_parent_event(&mut bytes).err(),
                2 => read_terminal_command(&mut bytes).err(),
                _ => read_terminal_event(&mut bytes).err(),
            }
            .unwrap();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(bytes.position(), 6);
        }
    }
}

#[test]
fn oversized_and_wrong_fixed_lengths_fail_before_body_allocation_or_read() {
    let mut parent = Cursor::new(((MAX_PARENT_FRAME + 1) as u32).to_be_bytes());
    assert!(read_parent_command(&mut parent).is_err());
    assert_eq!(parent.position(), 4);
    let mut terminal = Cursor::new(((MAX_TERMINAL_FRAME + 1) as u32).to_be_bytes());
    assert!(read_terminal_command(&mut terminal).is_err());
    assert_eq!(terminal.position(), 4);
    for (tag, expected) in [(17, 112), (18, 168), (19, 176)] {
        for length in [0, expected - 1, expected + 1, 2048] {
            let mut bytes = ((length + 2) as u32).to_be_bytes().to_vec();
            bytes.extend_from_slice(&[if tag <= 2 { PARENT_PROTOCOL } else { PROTOCOL }, tag]);
            let mut stream = Cursor::new(bytes);
            let result = if tag == 19 {
                read_terminal_event(&mut stream).map(|_| ())
            } else {
                read_terminal_command(&mut stream).map(|_| ())
            };
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(stream.position(), 6);
        }
    }
}

#[test]
fn incompatible_version_and_truncated_frames_fail_closed() {
    let mut wrong = frame(1, br#"{"kind":"shutdown"}"#);
    wrong[4] = PARENT_PROTOCOL + 1;
    let mut stream = Cursor::new(wrong);
    assert!(read_parent_command(&mut stream).is_err());
    assert_eq!(stream.position(), 6);
    let valid = frame(1, br#"{"kind":"shutdown"}"#);
    for length in 0..valid.len() {
        assert!(read_parent_command(&mut Cursor::new(&valid[..length])).is_err());
    }
}

#[test]
fn strict_json_rejects_unknown_fields_duplicate_fields_and_roles() {
    for payload in [
        br#"{"kind":"shutdown","secret":"23456789"}"#.as_slice(),
        br#"{"kind":"shutdown","kind":"shutdown"}"#,
        br#"{"kind":"initialize","channel":"release","channel":"development"}"#,
        br#"{"kind":"initialize","channel":"preview"}"#,
        br#"{"kind":"code","code":"23456789"}"#,
        br#"{"kind":"shutdown"} {}"#,
    ] {
        let error = read_parent_command(&mut Cursor::new(frame(1, payload))).unwrap_err();
        assert_eq!(error.to_string(), "invalid owner frame");
        assert!(!error.to_string().contains("23456789"));
    }
    for payload in [
        br#"{"kind":"watch","role":"controller"}"#.as_slice(),
        br#"{"kind":"watch","connection":1}"#,
        br#"{"kind":"code","code":"23456789"}"#,
        br#"{"kind":"result_query","token":"sensitive"}"#,
        br#"{"kind":"initialize","channel":"release"}"#,
    ] {
        let error = read_terminal_command(&mut Cursor::new(frame(3, payload)))
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "invalid owner frame");
    }
}

#[test]
fn identifiers_are_canonical_hex_and_numbers_are_nonzero() {
    let value = serde_json::to_value(key()).unwrap();
    assert_eq!(value["owner"], "01".repeat(32));
    assert_eq!(value["request"], "02".repeat(32));
    assert_eq!(
        serde_json::from_value::<AttemptKey>(value.clone()).unwrap(),
        key()
    );
    for text in [
        "ab".repeat(31),
        "AB".repeat(32),
        "g0".repeat(32),
        "ab".repeat(33),
    ] {
        let mut bad = value.clone();
        bad["owner"] = text.into();
        assert!(serde_json::from_value::<AttemptKey>(bad).is_err());
    }
    for number in [
        serde_json::json!(0),
        serde_json::json!(-1),
        serde_json::json!(1.5),
        serde_json::json!("3"),
    ] {
        let mut bad = value.clone();
        bad["number"] = number;
        assert!(serde_json::from_value::<AttemptKey>(bad).is_err());
    }
    assert!(serde_json::from_str::<RendererEpoch>("0").is_err());
    assert!(serde_json::to_string(&RendererEpoch(0)).is_err());
    let mut bad = value;
    bad["connection"] = serde_json::json!(1);
    assert!(serde_json::from_value::<AttemptKey>(bad).is_err());
}

#[test]
fn binary_tuple_owner_and_attempt_number_are_validated() {
    let query = TerminalCommand::ResultQuery {
        key: transfer(),
        token: ResultToken::parse(&[10; 32]).unwrap(),
    };
    let mut bytes = Zeroizing::new(Vec::new());
    write_terminal_command(&mut *bytes, &query).unwrap();
    bytes[6] ^= 1;
    assert!(read_terminal_command(&mut Cursor::new(bytes.as_slice())).is_err());
    bytes[6] ^= 1;
    bytes[6 + 32 + 64..6 + 32 + 72].fill(0);
    assert!(read_terminal_command(&mut Cursor::new(bytes.as_slice())).is_err());
}

#[test]
fn window_payload_limits_and_renderer_schema_are_enforced() {
    for input in [
        WindowInput::Offer { sdp: String::new() },
        WindowInput::Offer {
            sdp: "a".repeat(262145),
        },
        WindowInput::Offer {
            sdp: "v=0\0".into(),
        },
        WindowInput::Ice {
            mid: "a".repeat(257),
            mline: 0,
            candidate: "x".into(),
        },
        WindowInput::Ice {
            mid: "0\n".into(),
            mline: 0,
            candidate: "x".into(),
        },
        WindowInput::Ice {
            mid: "0".into(),
            mline: u32::MAX,
            candidate: "x".into(),
        },
        WindowInput::Ice {
            mid: "0".into(),
            mline: 0,
            candidate: "x\r".into(),
        },
        WindowInput::Ice {
            mid: "0".into(),
            mline: 0,
            candidate: "x".repeat(8193),
        },
    ] {
        let mut bytes = Vec::new();
        assert!(write_parent_command(
            &mut bytes,
            &ParentCommand::WindowInput {
                attempt: key(),
                window: window(),
                input
            }
        )
        .is_err());
        assert!(bytes.is_empty());
    }
    for value in [
        serde_json::json!({"schema_version":2,"kind":"authenticated"}),
        serde_json::json!({"schema_version":1,"kind":"authenticated","extra":true}),
        serde_json::json!({"schema_version":1,"kind":"authenticated","view_only_reason":null}),
        serde_json::json!({"schema_version":1,"kind":"authenticated","view_only_reason":"other"}),
        serde_json::json!({"schema_version":1,"kind":"authenticated","view_only_reason":"same_device","extra":true}),
        serde_json::json!({"schema_version":1,"kind":"error","code":"raw_detail"}),
        serde_json::json!({"schema_version":1,"kind":"clipboard_result","id":"AB".repeat(16),"status":"success","busy":false,"available":true}),
        serde_json::json!({"schema_version":1,"kind":"clipboard_result","id":"ab".repeat(16),"status":"pretend_success","busy":false,"available":true}),
    ] {
        assert!(WindowEvent::from_renderer_json(value).is_err());
    }
}

#[test]
fn targets_reject_noncanonical_nonprivate_or_mismatched_addresses() {
    for route in [
        "127.0.0.1:49379".to_string(),
        synthetic_route([169, 254, 1, 1], 49379),
        synthetic_route([100, 64, 0, 1], 49379),
        "192.0.2.1:49379".to_string(),
        synthetic_route([192, 168, 1, 1], 49380),
        SocketAddrV6::new(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1), 49379, 0, 0).to_string(),
        format!("{}.168.001.1:49379", 192),
    ] {
        assert!(Target::Lan {
            route,
            saved: None,
            expected_instance: None
        }
        .validate()
        .is_err());
    }
    for octets in [[10, 1, 2, 3], [172, 16, 0, 1], [192, 168, 1, 1]] {
        assert!(validate_lan_route(&synthetic_route(octets, 49379)).is_ok());
    }
    assert!(Target::Tailscale {
        target: crate::viewer::Target::Literal {
            address: synthetic_route([192, 168, 1, 1], 49379)
        },
        expected_instance: None,
    }
    .validate()
    .is_err());
}

fn device(value: u8) -> SavedDevice {
    SavedDevice {
        handle: [value; 16],
        route: synthetic_route([192, 168, 1, 1], 49379),
        state: SavedDeviceState::Pending {},
    }
}

#[test]
fn inventory_pages_are_bounded_sorted_and_have_an_exact_last_handle_cursor() {
    let devices: Vec<_> = (0..MAX_DEVICES as u8).map(device).collect();
    let event = TerminalEvent::Devices {
        devices,
        next: Some([(MAX_DEVICES - 1) as u8; 16]),
        partial: false,
    };
    event_roundtrip(&event);
    let value: serde_json::Value = serde_json::from_slice(&event.json().unwrap()).unwrap();
    assert_eq!(value["devices"][0]["handle"], "00".repeat(16));
    assert_eq!(value["next"], "1f".repeat(16));
    for event in [
        TerminalEvent::Devices {
            devices: (0..=MAX_DEVICES as u8).map(device).collect(),
            next: None,
            partial: false,
        },
        TerminalEvent::Devices {
            devices: vec![device(1), device(1)],
            next: None,
            partial: false,
        },
        TerminalEvent::Devices {
            devices: vec![device(2), device(1)],
            next: None,
            partial: false,
        },
        TerminalEvent::Devices {
            devices: vec![device(1)],
            next: Some([2; 16]),
            partial: false,
        },
        TerminalEvent::Devices {
            devices: Vec::new(),
            next: Some([2; 16]),
            partial: false,
        },
    ] {
        let mut bytes = Vec::new();
        assert!(write_terminal_event(&mut bytes, &event).is_err());
        assert!(bytes.is_empty());
    }
}

/// A listening, vacant host's answer to a saved pairing's status check, in the three words
/// that differ between host platforms.
fn answer(screen_capture: &str, accessibility: &str, desktop: &str) -> HostSnapshot {
    HostSnapshot {
        listener: "listening".into(),
        screen_capture: screen_capture.into(),
        accessibility: accessibility.into(),
        desktop: desktop.into(),
        ..HostSnapshot::default()
    }
}

fn answered(handle: u8, snapshot: HostSnapshot) -> SavedDevice {
    SavedDevice {
        state: SavedDeviceState::Authenticated {
            instance: "ab".repeat(32).parse().unwrap(),
            snapshot: Box::new(snapshot),
        },
        ..device(handle)
    }
}

#[test]
fn authenticated_inventory_carries_what_each_host_platform_answers_and_no_other_words() {
    // The writers: rdx-host's public_host.rs (macOS, idle with its grants) and
    // windows_owned.rs `capabilities` (after a desktop preflight, with and without input).
    let answers = [
        answer("granted", "granted", "verification_pending"),
        answer("verified", "verified", "preflight_verified"),
        answer("verified", "unknown", "preflight_verified"),
    ];
    event_roundtrip(&TerminalEvent::Devices {
        devices: answers
            .into_iter()
            .zip(1..)
            .map(|(a, h)| answered(h, a))
            .collect(),
        next: None,
        partial: false,
    });
    let hostile = [
        HostSnapshot {
            listener: "pretend_ready".into(),
            ..answer("verified", "verified", "preflight_verified")
        },
        answer(
            "verified",
            "verified",
            "\u{1b}]52;c;aGk=\u{7}preflight_verified",
        ),
        answer("verified\u{202e}", "verified", "preflight_verified"),
    ];
    for snapshot in hostile {
        let page = TerminalEvent::Devices {
            devices: vec![answered(1, snapshot)],
            next: None,
            partial: false,
        };
        let mut bytes = Vec::new();
        assert!(write_terminal_event(&mut bytes, &page).is_err());
        assert!(bytes.is_empty());
    }
}

#[test]
fn a_host_that_answers_in_words_no_host_sends_leaves_the_rest_of_its_page() {
    let instance: crate::HostInstance = "ab".repeat(32).parse().unwrap();
    let windows = answer("verified", "verified", "preflight_verified");
    let hostile = answer("verified", "verified", "\u{1b}[2Acapture_observed");
    let page = TerminalEvent::Devices {
        devices: vec![
            SavedDevice {
                state: SavedDeviceState::answered(instance.clone(), windows.clone()),
                ..device(1)
            },
            SavedDevice {
                state: SavedDeviceState::answered(instance, hostile),
                ..device(2)
            },
        ],
        next: None,
        partial: false,
    };
    let mut bytes = Vec::new();
    write_terminal_event(&mut bytes, &page).unwrap();
    let read = read_terminal_event(&mut Cursor::new(bytes)).unwrap();
    let TerminalEvent::Devices { devices, .. } = read else {
        panic!("a page of devices reads back as one");
    };
    assert!(matches!(
        &devices[0].state,
        SavedDeviceState::Authenticated { snapshot, .. } if **snapshot == windows
    ));
    // Nothing of an unreadable answer is passed on, and it opens nothing: the row says only
    // that its check gave nothing to go on.
    assert!(matches!(devices[1].state, SavedDeviceState::Unavailable {}));
}

#[test]
fn encoding_checks_total_frame_size_before_writing_any_bytes() {
    let input = ParentCommand::WindowInput {
        attempt: key(),
        window: window(),
        input: WindowInput::Offer {
            sdp: "\u{1}".repeat(262144),
        },
    };
    let mut bytes = Vec::new();
    assert!(write_parent_command(&mut bytes, &input).is_err());
    assert!(bytes.is_empty());
    let devices = (0..MAX_DEVICES as u8)
        .map(|value| {
            let mut device = device(value);
            let snapshot = HostSnapshot {
                endpoints: (0..32)
                    .map(|_| crate::HostEndpoint {
                        transport: crate::HostTransport::Lan,
                        address: synthetic_route([192, 168, 1, 1], 49379).parse().unwrap(),
                    })
                    .collect(),
                ..HostSnapshot::default()
            };
            device.state = SavedDeviceState::Authenticated {
                instance: "ab".repeat(32).parse().unwrap(),
                snapshot: Box::new(snapshot),
            };
            device
        })
        .collect();
    assert!(write_terminal_event(
        &mut bytes,
        &TerminalEvent::Devices {
            devices,
            next: None,
            partial: false
        }
    )
    .is_err());
    assert!(bytes.is_empty());
}

struct FlushFailure {
    written: usize,
}
impl Write for FlushFailure {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.written += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Err(io::ErrorKind::TimedOut.into())
    }
}
#[test]
fn write_returns_flush_failure_instead_of_claiming_delivery() {
    let message = TerminalCommand::Code {
        attempt: key(),
        prompt: PromptId::from_bytes([1; 32]),
        code: PairingCode::parse(b"23456789").unwrap(),
    };
    let mut writer = FlushFailure { written: 0 };
    assert_eq!(
        write_terminal_command(&mut writer, &message)
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
    assert_eq!(writer.written, 118);
}

#[test]
fn managed_open_requires_an_instance_and_retains_it_in_both_target_domains() {
    for lan in [false, true] {
        for expected in [None, Some("a".repeat(64).parse().unwrap())] {
            let target = if lan {
                Target::Lan {
                    route: synthetic_route([192, 168, 1, 1], 49379),
                    saved: Some([1; 16]),
                    expected_instance: expected.clone(),
                }
            } else {
                Target::Tailscale {
                    target: crate::viewer::Target::Selected {
                        endpoints: vec![synthetic_route([100, 64, 0, 1], 49379)],
                        node: "synthetic-node".into(),
                    },
                    expected_instance: expected.clone(),
                }
            };
            let mut bytes = Vec::new();
            let accepted = write_terminal_command(
                &mut bytes,
                &TerminalCommand::Open {
                    request: key().request,
                    mode: RequestMode::Managed,
                    target: target.clone(),
                    detail: None,
                    display: None,
                    app: None,
                },
            );
            assert_eq!(accepted.is_ok(), expected.is_some());
            if accepted.is_ok() {
                let TerminalCommand::Open { target, .. } =
                    read_terminal_command(&mut Cursor::new(bytes)).unwrap()
                else {
                    panic!("wrong command")
                };
                assert_eq!(target.expected_instance(), expected.as_ref());
            }
            command_roundtrip(&TerminalCommand::Open {
                request: key().request,
                mode: RequestMode::Direct,
                target,
                detail: None,
                display: None,
                app: None,
            });
        }
    }
}

#[test]
fn native_clipboard_payloads_are_private_canonical_bounded_and_redacted() {
    let id = NativeOperationId::parse(&"08".repeat(16)).unwrap();
    for text in [
        String::new(),
        "\0".repeat(MAX_CLIPBOARD_BYTES),
        "é".repeat(MAX_CLIPBOARD_BYTES / 2),
    ] {
        let message = ParentEvent::NativeClipboard {
            attempt: key(),
            window: window(),
            request: NativeRequest::Write {
                id: id.clone(),
                deadline_ns: "18446744073709551615".into(),
                text: ClipboardText::from_text(&text).unwrap(),
            },
        };
        let mut bytes = Vec::new();
        write_parent_event(&mut bytes, &message).unwrap();
        assert!(bytes.len() < 384 * 1024);
        assert_eq!(bytes[4], PARENT_PROTOCOL);
        let ParentEvent::NativeClipboard {
            request: NativeRequest::Write { text: decoded, .. },
            ..
        } = read_parent_event(&mut Cursor::new(bytes)).unwrap()
        else {
            panic!()
        };
        assert_eq!(&**decoded.decode().unwrap(), text);
    }
    assert!(ClipboardText::from_text(&"x".repeat(MAX_CLIPBOARD_BYTES + 1)).is_err());
    let private = ClipboardText::from_text("synthetic-private-payload").unwrap();
    assert!(!format!("{private:?}").contains("synthetic"));
    for encoded in ["YQ", "YR==", "/w==", "YQ==\n"] {
        let completion = serde_json::json!({"kind":"native_clipboard","attempt":key(),"window":window(),"completion":{"kind":"text","id":id,"text":encoded}});
        assert!(read_parent_command(&mut Cursor::new(frame(
            1,
            &serde_json::to_vec(&completion).unwrap()
        )))
        .is_err());
    }
    let forged = serde_json::json!({"kind":"window_input","attempt":key(),"window":window(),"input":{"kind":"native_clipboard","completion":{"kind":"no_text","id":id}}});
    assert!(read_parent_command(&mut Cursor::new(frame(
        1,
        &serde_json::to_vec(&forged).unwrap()
    )))
    .is_err());
}

#[test]
fn parent_and_terminal_protocol_versions_fail_closed() {
    let mut bytes = Vec::new();
    write_parent_command(&mut bytes, &ParentCommand::Shutdown {}).unwrap();
    bytes[4] = PARENT_PROTOCOL - 1;
    assert!(read_parent_command(&mut Cursor::new(bytes)).is_err());
    let mut bytes = Vec::new();
    write_terminal_command(&mut bytes, &TerminalCommand::Cancel { attempt: key() }).unwrap();
    assert_eq!(bytes[4], PROTOCOL);
    assert!(read_terminal_command(&mut Cursor::new(bytes)).is_ok());
}

#[test]
fn recovery_wire_requires_one_exact_request_generation() {
    let newer = AttemptKey {
        number: AttemptNumber(7),
        ..key()
    };
    let waiting = ParentEvent::RecoveryWaiting {
        origin: key(),
        attempt: newer,
    };
    assert!(waiting.validate().is_ok());
    for attempt in [
        AttemptKey {
            request: RequestId::from_bytes([9; 32]),
            ..newer
        },
        AttemptKey {
            owner: OwnerInstance::from_bytes([9; 32]),
            ..newer
        },
        AttemptKey {
            number: AttemptNumber(2),
            ..newer
        },
    ] {
        assert!(ParentEvent::RecoveryWaiting {
            origin: key(),
            attempt,
        }
        .validate()
        .is_err());
    }
    let mut bytes = Vec::new();
    write_parent_command(&mut bytes, &ParentCommand::CancelRecovery { origin: key() }).unwrap();
    assert_eq!(bytes[4], PARENT_PROTOCOL);
    bytes.clear();
    write_parent_command(&mut bytes, &ParentCommand::AbortRecovery { origin: key() }).unwrap();
    assert_eq!(bytes[4], PARENT_PROTOCOL);
    assert!(matches!(
        read_parent_command(&mut Cursor::new(bytes)).unwrap(),
        ParentCommand::AbortRecovery { origin } if origin == key()
    ));
    for payload in [
        serde_json::json!({"kind":"abort_recovery","origin":key(),"extra":true}),
        serde_json::json!({"kind":"abort_recovery","origin":{"number":0,"owner":key().owner,"request":key().request}}),
    ] {
        assert!(read_parent_command(&mut Cursor::new(frame(
            1,
            &serde_json::to_vec(&payload).unwrap()
        )))
        .is_err());
    }
}

/// A frame of the owner, as the JSON a viewer is sent.
fn parent_json(event: &ParentEvent) -> String {
    let mut bytes = Vec::new();
    write_parent_event(&mut bytes, event).unwrap();
    String::from_utf8(bytes.split_off(6)).unwrap()
}

/// The frames that end an attempt and a recovery, as the JSON a viewer is sent.
fn ends(reason: Option<EndReason>) -> [String; 2] {
    let outcome = ViewerOutcome::Fatal;
    let closed = ParentEvent::AttemptClosed {
        attempt: key(),
        outcome,
        reason,
    };
    let ended = ParentEvent::RecoveryEnded {
        origin: key(),
        outcome,
        reason,
    };
    [closed, ended].map(|event| parent_json(&event))
}

/// An end the host did not refuse is what every end was before a reason could be given. It
/// must not change by a byte: the frames of the shared fixture are compared as they were.
#[test]
fn an_end_without_a_reason_keeps_its_bytes_and_a_refusal_adds_only_that_field() {
    let attempt = format!(
        r#"{{"owner":"{}","request":"{}","number":3}}"#,
        "01".repeat(32),
        "02".repeat(32)
    );
    let plain = [
        format!(r#"{{"kind":"attempt_closed","attempt":{attempt},"outcome":"fatal"}}"#),
        format!(r#"{{"kind":"recovery_ended","origin":{attempt},"outcome":"fatal"}}"#),
    ];
    assert_eq!(ends(None), plain);
    let refused = ends(Some(EndReason::NotPermitted));
    for (refused, plain) in refused.iter().zip(&plain) {
        let body = plain.strip_suffix('}').unwrap();
        assert_eq!(refused, &format!(r#"{body},"reason":"not_permitted"}}"#));
        let read = read_parent_event(&mut Cursor::new(frame(2, refused.as_bytes()))).unwrap();
        let reason = match read {
            ParentEvent::AttemptClosed { reason, .. } => reason,
            ParentEvent::RecoveryEnded { reason, .. } => reason,
            _ => panic!("an end was read as another event"),
        };
        assert_eq!(reason, Some(EndReason::NotPermitted));
    }
}

#[test]
fn the_reason_of_an_end_has_one_encoding() {
    for plain in ends(None) {
        let body = plain.strip_suffix('}').unwrap();
        for field in [
            r#""reason":null"#,
            r#""reason":"refused""#,
            r#""reason":["not_permitted"]"#,
            r#""reason":"not_permitted","x":1"#,
        ] {
            let payload = format!("{body},{field}}}");
            let read = read_parent_event(&mut Cursor::new(frame(2, payload.as_bytes())));
            assert!(read.is_err(), "{payload}");
        }
    }
}

/// The development builds that could join a host without a pairing code named that in
/// fields and words of their own, on a terminal's frames and on a viewer's. None of them was
/// released and this build has no such way in, so it reads what such a peer still sends as it
/// reads anything it does not know: a field or an end word fails the frame, which ends that
/// connection, and a step is passed over like any step of a later owner.
#[test]
fn what_named_a_join_without_a_pairing_code_is_read_as_anything_unknown_is() {
    let read = |tag: u8, payload: &str| Cursor::new(frame(tag, payload.as_bytes()));
    let command = |payload: &str| read_terminal_command(&mut read(3, payload)).is_ok();
    let event = |payload: &str| read_terminal_event(&mut read(4, payload)).is_ok();
    let parent = |payload: &str| read_parent_event(&mut read(2, payload)).is_ok();
    let with = |plain: &str, field: &str| format!("{},{field}}}", plain.strip_suffix('}').unwrap());
    let route = synthetic_route([192, 168, 1, 2], 49379);

    let unpaired = TerminalCommand::Open {
        request: key().request,
        mode: RequestMode::Direct,
        target: Target::Lan {
            route: route.clone(),
            saved: None,
            expected_instance: None,
        },
        detail: None,
        display: None,
        app: None,
    };
    let host_key = format!(r#""no_code":{{"host_key":"{}"}}"#, "0a".repeat(44));
    let start = r#"{"kind":"discover_start","mode":"browse"}"#.to_owned();
    for (plain, field) in [
        (start, r#""lan_access":"no_code""#),
        (text(unpaired.json()), host_key.as_str()),
    ] {
        assert!(command(&plain), "{plain}");
        assert!(!command(&with(&plain, field)), "{field}");
    }

    let mut row = discovery_row(3, "Synthetic host", None);
    row.trust = DiscoveryTrust::Unverified;
    let row = serde_json::to_string(&row).unwrap();
    let offered = with(&row, &format!(r#""no_code":{{"route":"{route}"}}"#));
    let listed = |row: &str| snapshot_json(r#""partial":false"#).replace("[]", &format!("[{row}]"));
    assert!(event(&listed(&row)));
    assert!(!event(&listed(&offered)));
    assert!(event(r#"{"kind":"error","code":"internal"}"#));
    assert!(!event(r#"{"kind":"error","code":"no_code_ended"}"#));
    for name in ["saved_pairing_mismatch", "joining_without_code"] {
        let payload = step_json(&format!(r#""{name}""#));
        let passed_over = AttemptStep::Unknown;
        assert!(matches!(
            read_terminal_event(&mut read(4, &payload)).unwrap(),
            TerminalEvent::Step { step, .. } if step == passed_over
        ));
    }

    let (attempt, window) = (key(), window());
    let opened = parent_json(&ParentEvent::OpenWindow { attempt, window });
    let code = WindowError::NotPermitted;
    let refused = parent_json(&ParentEvent::WindowEvent {
        attempt,
        window,
        event: WindowEvent::Error { code },
    });
    let [closed, ended] = ends(Some(EndReason::NotPermitted));
    let withdrawn = |payload: &str| payload.replace("not_permitted", "no_code_ended");
    for (known, removed) in [
        (&opened, with(&opened, r#""lan_access":"no_code""#)),
        (&refused, withdrawn(&refused)),
        (&closed, withdrawn(&closed)),
        (&ended, withdrawn(&ended)),
    ] {
        assert!(parent(known), "{known}");
        assert!(!parent(&removed), "{removed}");
    }
}

/// The headed agent's words are read only by an owner built with them: any other closes the
/// terminal that sends one, as it does for every frame it cannot read, and a terminal built
/// without them takes a reply as a broken owner. The same holds on the parent's stream in
/// both directions, and a build without them writes none. The wire's number is the same for
/// both.
#[test]
fn an_agent_frame_is_read_only_by_a_build_with_the_agent_feature() {
    let is_known = cfg!(feature = "agent-mcp");
    let request = br#"{"kind":"agent","request":{"kind":"windows"}}"#;
    let read = read_terminal_command(&mut Cursor::new(frame(3, request)));
    assert_eq!(read.is_ok(), is_known);
    let reply = br#"{"kind":"agent","reply":{"kind":"done"}}"#;
    let read = read_terminal_event(&mut Cursor::new(frame(4, reply)));
    assert_eq!(read.is_ok(), is_known);
    let answer = br#"{"kind":"agent_reply","call":1,"reply":{"kind":"done"}}"#;
    let read = read_parent_command(&mut Cursor::new(frame(1, answer)));
    assert_eq!(read.is_ok(), is_known);
    let agent = AgentId::from_bytes([8; 16]);
    let events = [
        ParentEvent::AgentCall {
            call: AgentCall(1),
            agent,
            request: AgentRequest::Windows {},
        },
        ParentEvent::AgentGone { agent },
        ParentEvent::AgentTarget {
            attempt: key(),
            window: window(),
            target: "studio".into(),
        },
    ];
    for event in events {
        let payload = serde_json::to_vec(&event).unwrap();
        let read = read_parent_event(&mut Cursor::new(frame(2, &payload)));
        assert_eq!(read.is_ok(), is_known, "{event:?}");
        let written = write_parent_event(&mut Vec::new(), &event);
        assert_eq!(written.is_ok(), is_known, "{event:?}");
    }
    let chunk = TerminalEvent::AgentChunk {
        index: 0,
        bytes: vec![1],
    };
    assert_eq!(
        write_terminal_event(&mut Vec::new(), &chunk).is_ok(),
        is_known
    );
    let command = TerminalCommand::Agent {
        request: AgentRequest::Windows {},
    };
    let written = write_terminal_command(&mut Vec::new(), &command);
    assert_eq!(written.is_ok(), is_known);
    assert_eq!(PROTOCOL, 2);
}

/// A text costs most where JSON escapes each character to six bytes. The longest such text
/// a request or a reply may carry fits a terminal frame, and one character more is refused
/// before any frame is made, so an agent's clipboard never cuts its own connection.
#[cfg(feature = "agent-mcp")]
#[test]
fn the_longest_agent_text_fits_a_terminal_frame_and_a_longer_one_is_refused() {
    let longest = "\u{1}".repeat((MAX_AGENT_TEXT - 2) / 6);
    let longer = format!("{longest}\u{1}");
    let reply = |text: &str| TerminalEvent::Agent {
        reply: AgentReply::Clipboard { text: text.into() },
    };
    let request = |text: &str| TerminalCommand::Agent {
        request: AgentRequest::ClipboardWrite { text: text.into() },
    };
    let mut bytes = Vec::new();
    write_terminal_event(&mut bytes, &reply(&longest)).unwrap();
    assert!(bytes.len() <= MAX_TERMINAL_FRAME + 4, "{}", bytes.len());
    assert!(read_terminal_event(&mut Cursor::new(bytes)).is_ok());
    let mut bytes = Vec::new();
    write_terminal_command(&mut bytes, &request(&longest)).unwrap();
    assert!(read_terminal_command(&mut Cursor::new(bytes)).is_ok());
    assert!(reply(&longer).validate().is_err());
    assert!(request(&longer).validate().is_err());
    let answer = ParentCommand::AgentReply {
        call: AgentCall(1),
        reply: AgentReply::Clipboard { text: longer },
    };
    assert!(answer.validate().is_err());
}

/// The longest list of windows, each target as long as it may be and all of it escaped, fits
/// a terminal frame.
#[cfg(feature = "agent-mcp")]
#[test]
fn the_largest_agent_window_list_fits_a_terminal_frame() {
    let windows = (0..MAX_AGENT_WINDOWS as u64)
        .map(|window| AgentWindow {
            window: u64::MAX - window,
            target: Some("\"".repeat(MAX_AGENT_TARGET)),
            state: AgentSessionState::Recovering,
            has_agent: true,
        })
        .collect();
    let largest = TerminalEvent::Agent {
        reply: AgentReply::Windows { windows },
    };
    let mut bytes = Vec::new();
    write_terminal_event(&mut bytes, &largest).unwrap();
    assert!(bytes.len() <= MAX_TERMINAL_FRAME + 4, "{}", bytes.len());
}

/// An agent's info names the host's features as its session does: at most 16 names of at
/// most 32 lowercase letters, digits, `_` or `-`, and the most of them fit a terminal frame.
/// Any other list is refused, and an answer without the platform or the features, an older
/// app's, reads as saying neither.
#[cfg(feature = "agent-mcp")]
#[test]
fn an_agents_info_carries_at_most_sixteen_short_feature_names() {
    let info = |features: Vec<String>| TerminalEvent::Agent {
        reply: AgentReply::Info {
            info: AgentInfo {
                window: u64::MAX,
                state: AgentSessionState::Recovering,
                input: Some(AgentInputState::ViewOnly),
                paused_by_owner: true,
                stats: AgentStats {
                    rtt_us: Some(u32::MAX),
                    frames_presented_per_second: Some(f64::MAX),
                    bitrate_received_bps: Some(u64::MAX),
                    encoded_width: Some(u32::MAX),
                    encoded_height: Some(u32::MAX),
                },
                host_platform: Some(AgentHostPlatform::Windows),
                features,
            },
        },
    };
    let longest = "_".repeat(MAX_AGENT_FEATURE);
    let most = vec![longest.clone(); MAX_AGENT_FEATURES];
    let mut bytes = Vec::new();
    write_terminal_event(&mut bytes, &info(most.clone())).unwrap();
    assert!(bytes.len() <= MAX_TERMINAL_FRAME + 4, "{}", bytes.len());
    assert!(read_terminal_event(&mut Cursor::new(bytes)).is_ok());
    let mut more = most;
    more.push("input".into());
    let refused = [
        more,
        vec![String::new()],
        vec![format!("{longest}_")],
        vec!["Input".into()],
        vec!["in put".into()],
        vec!["inp\u{fc}t".into()],
    ];
    for features in refused {
        let event = info(features.clone());
        assert!(event.validate().is_err(), "{features:?}");
    }
    let older = br#"{"kind":"agent","reply":{"kind":"info","info":{"window":7,"state":"presenting","input":null,"paused_by_owner":false,"stats":{"rtt_us":null,"frames_presented_per_second":null,"bitrate_received_bps":null,"encoded_width":null,"encoded_height":null}}}}"#;
    let read = read_terminal_event(&mut Cursor::new(frame(4, older)));
    let Ok(TerminalEvent::Agent {
        reply: AgentReply::Info { info },
    }) = read
    else {
        panic!("an older app's info was not read as one");
    };
    assert_eq!((info.host_platform, info.features.len()), (None, 0));
}

/// Every agent request and reply reads back as written, on the terminal wire and on the
/// parent's, and a call or a window numbered 0 is refused.
#[cfg(feature = "agent-mcp")]
#[test]
fn agent_requests_and_replies_roundtrip_and_zero_is_refused() {
    let inputs = [
        AgentInput::Key {
            usage: 4,
            down: true,
        },
        AgentInput::Pointer { x: 0, y: 65535 },
        AgentInput::Button {
            button: AgentButton::Secondary,
            down: false,
            x: 1,
            y: 2,
        },
        AgentInput::Wheel {
            x: 3,
            y: 4,
            dx: -5,
            dy: 6,
        },
    ];
    let mut requests = vec![
        AgentRequest::Windows {},
        AgentRequest::Attach { window: 7 },
        AgentRequest::ClipboardWrite {
            text: "text".into(),
        },
        AgentRequest::ClipboardRead {},
        AgentRequest::Displays {},
        AgentRequest::SelectDisplay { id: 2 },
        AgentRequest::Info {},
        AgentRequest::Detach {},
        AgentRequest::Screenshot {},
    ];
    requests.extend(inputs.map(|input| AgentRequest::Input { input }));
    let agent = AgentId::from_bytes([8; 16]);
    for request in requests {
        command_roundtrip(&TerminalCommand::Agent {
            request: request.clone(),
        });
        let call = ParentEvent::AgentCall {
            call: AgentCall(9),
            agent,
            request,
        };
        let mut bytes = Vec::new();
        write_parent_event(&mut bytes, &call).unwrap();
        assert!(read_parent_event(&mut Cursor::new(bytes)).is_ok());
    }
    let info = AgentInfo {
        window: 7,
        state: AgentSessionState::Presenting,
        input: Some(AgentInputState::Controlling),
        paused_by_owner: true,
        stats: AgentStats {
            rtt_us: Some(1000),
            frames_presented_per_second: Some(60.0),
            ..AgentStats::default()
        },
        host_platform: Some(AgentHostPlatform::Macos),
        features: vec!["input".into(), "clipboard".into()],
    };
    let displays = AgentDisplays {
        available: true,
        current: Some(5),
        switching: false,
        displays: vec![AgentDisplay {
            id: 5,
            is_main: true,
            is_selectable: true,
            pixel_width: 2560,
            pixel_height: 1440,
        }],
    };
    let replies = [
        AgentReply::Windows { windows: vec![] },
        AgentReply::Attached { window: 7 },
        AgentReply::Done {},
        AgentReply::Clipboard {
            text: "text".into(),
        },
        AgentReply::Displays { displays },
        AgentReply::Info { info },
        AgentReply::Refused {
            reason: AgentRefusal::PausedByOwner,
        },
    ];
    for reply in replies {
        event_roundtrip(&TerminalEvent::Agent {
            reply: reply.clone(),
        });
        parent_roundtrip(&ParentCommand::AgentReply {
            call: AgentCall(9),
            reply,
        });
    }
    let refused = [
        br#"{"kind":"agent","request":{"kind":"attach","window":0}}"#.as_slice(),
        br#"{"kind":"agent","request":{"kind":"select_display","id":0}}"#,
    ];
    for payload in refused {
        let read = read_terminal_command(&mut Cursor::new(frame(3, payload)));
        assert!(read.is_err());
    }
    let unnumbered = ParentCommand::AgentReply {
        call: AgentCall(0),
        reply: AgentReply::Done {},
    };
    assert!(unnumbered.validate().is_err());
    for bad_reply in [
        AgentReply::Attached { window: 0 },
        AgentReply::Windows {
            windows: vec![AgentWindow {
                window: 0,
                target: None,
                state: AgentSessionState::Presenting,
                has_agent: false,
            }],
        },
        AgentReply::Info {
            info: AgentInfo {
                window: 0,
                state: AgentSessionState::Presenting,
                input: None,
                paused_by_owner: false,
                stats: AgentStats::default(),
                host_platform: None,
                features: vec![],
            },
        },
        AgentReply::Info {
            info: AgentInfo {
                window: 7,
                state: AgentSessionState::Presenting,
                input: None,
                paused_by_owner: false,
                stats: AgentStats {
                    frames_presented_per_second: Some(f64::NAN),
                    ..AgentStats::default()
                },
                host_platform: None,
                features: vec![],
            },
        },
        AgentReply::Info {
            info: AgentInfo {
                window: 7,
                state: AgentSessionState::Presenting,
                input: None,
                paused_by_owner: false,
                stats: AgentStats {
                    frames_presented_per_second: Some(f64::INFINITY),
                    ..AgentStats::default()
                },
                host_platform: None,
                features: vec![],
            },
        },
        AgentReply::Displays {
            displays: AgentDisplays {
                available: true,
                current: Some(0),
                switching: false,
                displays: vec![],
            },
        },
        AgentReply::Displays {
            displays: AgentDisplays {
                available: true,
                current: None,
                switching: false,
                displays: vec![AgentDisplay {
                    id: 0,
                    is_main: true,
                    is_selectable: true,
                    pixel_width: 1920,
                    pixel_height: 1080,
                }],
            },
        },
    ] {
        assert!(bad_reply.validate().is_err(), "{bad_reply:?}");
    }
}

#[cfg(feature = "agent-mcp")]
fn screenshot(width: u32, height: u32) -> (AgentScreenshot, Vec<u8>) {
    let header = AgentScreenshot::new(5, width, height, AgentMatrix::Bt709, false).unwrap();
    let planes = (0..header.planes_len()).map(|index| index as u8).collect();
    (header, planes)
}

/// A screenshot reaches the terminal as one event that gives its size and the number of
/// chunks, then that many binary frames numbered from 0, each within a terminal frame; read
/// back in order, the chunks are the planes the app grabbed.
#[cfg(feature = "agent-mcp")]
#[test]
fn a_screenshot_arrives_as_its_header_then_numbered_chunks_each_within_a_terminal_frame() {
    let (header, planes) = screenshot(160, 121);
    assert_eq!(planes.len(), 160 * 121 + 61 * 160);
    assert_eq!(header.chunks, 2);
    let mut bytes = Vec::new();
    let reply = AgentReply::Screenshot { screenshot: header };
    write_terminal_event(&mut bytes, &TerminalEvent::Agent { reply }).unwrap();
    for (index, chunk) in planes.chunks(MAX_AGENT_CHUNK).enumerate() {
        let chunk = TerminalEvent::AgentChunk {
            index: index as u32,
            bytes: chunk.to_vec(),
        };
        write_terminal_event(&mut bytes, &chunk).unwrap();
    }
    let mut stream = Cursor::new(bytes);
    let Ok(TerminalEvent::Agent {
        reply: AgentReply::Screenshot { screenshot: read },
    }) = read_terminal_event(&mut stream)
    else {
        panic!("no screenshot header")
    };
    assert_eq!(read, header);
    let mut joined = Vec::new();
    for expected in 0..read.chunks {
        let start = stream.position() as usize;
        let Ok(TerminalEvent::AgentChunk { index, bytes }) = read_terminal_event(&mut stream)
        else {
            panic!("no chunk {expected}")
        };
        let frame = stream.position() as usize - start;
        assert!(frame <= MAX_TERMINAL_FRAME + 4, "{frame}");
        assert_eq!(index, expected);
        joined.extend_from_slice(&bytes);
    }
    assert_eq!(joined, planes);
}

/// A chunk is its number then its bytes under a tag of its own, never JSON; an empty chunk
/// and one past the cap are refused on both sides, and a reader refuses the oversized one
/// before it reads its bytes.
#[cfg(feature = "agent-mcp")]
#[test]
fn a_chunk_has_an_exact_layout_and_an_empty_or_oversized_chunk_is_refused() {
    let chunk = |bytes: Vec<u8>| TerminalEvent::AgentChunk { index: 3, bytes };
    let mut bytes = Vec::new();
    write_terminal_event(&mut bytes, &chunk(vec![7, 8])).unwrap();
    assert_eq!(bytes, [0, 0, 0, 8, PROTOCOL, 20, 0, 0, 0, 3, 7, 8]);
    let mut bytes = Vec::new();
    write_terminal_event(&mut bytes, &chunk(vec![1; MAX_AGENT_CHUNK])).unwrap();
    assert_eq!(bytes.len(), MAX_TERMINAL_FRAME + 4);
    assert!(read_terminal_event(&mut Cursor::new(bytes)).is_ok());
    for refused in [vec![], vec![1; MAX_AGENT_CHUNK + 1]] {
        let mut bytes = Vec::new();
        assert!(write_terminal_event(&mut bytes, &chunk(refused)).is_err());
        assert!(bytes.is_empty());
    }
    for length in [0, 4] {
        let mut stream = Cursor::new(frame(20, &vec![0; length]));
        assert!(read_terminal_event(&mut stream).is_err());
        assert_eq!(stream.position(), 6);
    }
    assert!(chunk(vec![1]).json().is_err());
}

/// A screenshot header is a picture of 1 to 8192 pixels a side whose chunks are exactly what
/// its planes take, so a terminal knows how much follows before any of it arrives.
#[cfg(feature = "agent-mcp")]
#[test]
fn a_screenshot_header_counts_exactly_the_chunks_its_planes_take() {
    for (width, height) in [
        (0, 1),
        (1, 0),
        (MAX_AGENT_SIDE + 1, 1),
        (1, MAX_AGENT_SIDE + 1),
    ] {
        assert!(AgentScreenshot::new(1, width, height, AgentMatrix::Bt601, true).is_none());
    }
    let (one, _) = screenshot(1, 1);
    assert_eq!((one.planes_len(), one.chunks), (3, 1));
    let (largest, _) = screenshot(MAX_AGENT_SIDE, MAX_AGENT_SIDE);
    assert_eq!(
        largest.planes_len(),
        MAX_AGENT_SIDE as usize * MAX_AGENT_SIDE as usize * 3 / 2
    );
    let (header, _) = screenshot(160, 121);
    for chunks in [0, 1, 3] {
        let reply = AgentReply::Screenshot {
            screenshot: AgentScreenshot { chunks, ..header },
        };
        assert!(TerminalEvent::Agent { reply }.validate().is_err());
    }
    let bt2020 = br#"{"kind":"agent","reply":{"kind":"screenshot","screenshot":{"frame_id":5,"width":2,"height":2,"matrix":"bt2020","full_range":true,"chunks":1}}}"#;
    assert!(read_terminal_event(&mut Cursor::new(frame(4, bt2020))).is_ok());
    let unknown = br#"{"kind":"agent","reply":{"kind":"screenshot","screenshot":{"frame_id":5,"width":2,"height":2,"matrix":"bt470","full_range":true,"chunks":1}}}"#;
    assert!(read_terminal_event(&mut Cursor::new(frame(4, unknown))).is_err());
    // Untrusted overflowing dimensions must be rejected without arithmetic panic.
    let huge = br#"{"kind":"agent","reply":{"kind":"screenshot","screenshot":{"frame_id":5,"width":4294967295,"height":4294967295,"matrix":"bt709","full_range":true,"chunks":1}}}"#;
    assert!(read_terminal_event(&mut Cursor::new(frame(4, huge))).is_err());
}

/// The app hands a screenshot to the owner in its own process, with planes that are exactly
/// the header's size, and never as a plain reply that would leave the terminal waiting for
/// chunks that never come. Neither crosses the parent wire.
#[cfg(feature = "agent-mcp")]
#[test]
fn the_app_hands_a_screenshot_over_only_with_planes_of_its_size_and_never_on_the_wire() {
    let (header, planes) = screenshot(160, 121);
    let handed = |planes: Vec<u8>| ParentCommand::AgentScreenshot {
        call: AgentCall(4),
        screenshot: header,
        planes: AgentPlanes::from(planes),
    };
    assert!(handed(planes.clone()).validate().is_ok());
    let mut short = planes.clone();
    short.pop();
    assert!(handed(short).validate().is_err());
    let mut bytes = Vec::new();
    assert!(write_parent_command(&mut bytes, &handed(planes)).is_err());
    assert!(bytes.is_empty());
    let plain = ParentCommand::AgentReply {
        call: AgentCall(4),
        reply: AgentReply::Screenshot { screenshot: header },
    };
    assert!(plain.validate().is_err());
    let unnumbered = ParentCommand::AgentScreenshot {
        call: AgentCall(0),
        screenshot: header,
        planes: AgentPlanes::from(vec![0; header.planes_len()]),
    };
    assert!(unnumbered.validate().is_err());
}

#[test]
fn agent_clipboard_messages_redact_debug() {
    let write = AgentRequest::ClipboardWrite {
        text: "synthetic-clipboard-write".into(),
    };
    assert!(!format!("{write:?}").contains("synthetic-clipboard-write"));
    let read = AgentReply::Clipboard {
        text: "synthetic-clipboard-read".into(),
    };
    assert!(!format!("{read:?}").contains("synthetic-clipboard-read"));
}
