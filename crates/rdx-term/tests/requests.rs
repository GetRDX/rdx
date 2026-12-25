//! Requests as `parseTmuxV2Request` reads them: what is accepted, and the code and request id
//! of every refusal.

use rdx_term::protocol::{parse_request, Direction, ErrorCode, Request, Split};
use serde_json::{json, Value};

const FIXTURES: &str = include_str!("fixtures/requests.ndjson");
const HOME: &str = "/home/example";
const EPOCH: &str = "EEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE";
const SUBSCRIPTION: &str = "SSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSS";

fn request(fields: Value) -> String {
    let mut object = json!({"protocol": "stdio-tmux", "version": 2, "request_id": "request-1"});
    for (key, value) in fields.as_object().unwrap() {
        object[key] = value.clone();
    }
    object.to_string()
}

fn parse(fields: Value) -> Request {
    parse_request(&request(fields), HOME).expect("request parses")
}

fn refusal(line: &str) -> (ErrorCode, Option<String>, String) {
    let error = parse_request(line, HOME).expect_err("request is refused");
    (error.code, error.request_id, error.message)
}

#[test]
fn every_fixture_request_parses_as_its_type_and_id() {
    for line in FIXTURES.lines() {
        let wire: Value = serde_json::from_str(line).unwrap();
        let parsed = parse_request(line, HOME).unwrap_or_else(|error| {
            panic!("fixture refused: {error}: {line}");
        });
        assert_eq!(parsed.type_name(), wire["type"]);
        assert_eq!(parsed.request_id(), wire["request_id"]);
    }
}

#[test]
fn attach_opts_in_to_reset_chunks_only_when_told_true() {
    assert_eq!(
        parse(json!({"type": "attach"})),
        Request::Attach {
            request_id: "request-1".into(),
            accept_pane_reset_chunks: false
        }
    );
    assert_eq!(
        parse(json!({"type": "attach", "accept_pane_reset_chunks": false})),
        Request::Attach {
            request_id: "request-1".into(),
            accept_pane_reset_chunks: false
        }
    );
    assert_eq!(
        parse(json!({"type": "attach", "accept_pane_reset_chunks": true})),
        Request::Attach {
            request_id: "request-1".into(),
            accept_pane_reset_chunks: true
        }
    );
}

#[test]
fn requests_carry_their_typed_fields() {
    assert_eq!(
        parse(json!({
            "type": "pane_input", "server_epoch": EPOCH, "subscription_id": SUBSCRIPTION,
            "pane_id": "%7", "data": "AAEbW0H/"
        })),
        Request::PaneInput {
            request_id: "request-1".into(),
            server_epoch: EPOCH.into(),
            pane_id: "%7".into(),
            subscription_id: SUBSCRIPTION.into(),
            data: vec![0x00, 0x01, 0x1b, 0x5b, 0x41, 0xff],
        }
    );
    assert_eq!(
        parse(json!({
            "type": "pane_resize", "server_epoch": EPOCH, "pane_id": "%7",
            "direction": "up", "cells": 1000
        })),
        Request::PaneResize {
            request_id: "request-1".into(),
            server_epoch: EPOCH.into(),
            pane_id: "%7".into(),
            direction: Direction::Up,
            cells: 1000,
        }
    );
    assert_eq!(
        parse(json!({
            "type": "pane_create", "server_epoch": EPOCH, "tab_id": "@2", "split": "vertical"
        })),
        Request::PaneCreate {
            request_id: "request-1".into(),
            server_epoch: EPOCH.into(),
            tab_id: "@2".into(),
            target_pane_id: None,
            split: Split::Vertical,
            cwd: None,
            title: None,
            split_percent: None,
        }
    );
}

#[test]
fn an_integral_number_written_as_a_float_counts_as_an_integer() {
    // JSON.parse reads 10000.0 and 1e3 as the integers 10000 and 1000.
    let select = |limit: Value| {
        parse_request(
            &request(json!({
                "type": "pane_select", "server_epoch": EPOCH, "pane_id": "%1",
                "history_line_limit": limit
            })),
            HOME,
        )
    };
    let limit_of = |parsed: Request| match parsed {
        Request::PaneSelect {
            history_line_limit, ..
        } => history_line_limit,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(limit_of(select(json!(10000.0)).unwrap()), Some(10000));
    assert_eq!(limit_of(select(json!(1e3)).unwrap()), Some(1000));
    assert_eq!(limit_of(select(json!(25000)).unwrap()), Some(25000));
    for refused in [json!(1.5), json!(0), json!(25001), json!("5"), json!(null)] {
        assert_eq!(
            select(refused.clone()).unwrap_err().code,
            ErrorCode::InvalidRequest,
            "{refused}"
        );
    }
}

#[test]
fn a_home_relative_cwd_expands_against_the_remote_home_and_is_normalised() {
    let cwd_of = |cwd: &str| {
        parse_request(
            &request(json!({
                "type": "tab_create", "server_epoch": EPOCH, "workspace_id": "$1", "cwd": cwd
            })),
            HOME,
        )
        .map(|parsed| match parsed {
            Request::TabCreate { cwd, .. } => cwd.unwrap(),
            other => panic!("unexpected {other:?}"),
        })
    };
    assert_eq!(cwd_of("~").unwrap(), HOME);
    assert_eq!(cwd_of("~/").unwrap(), HOME);
    assert_eq!(
        cwd_of("~/Documents/GitHub").unwrap(),
        "/home/example/Documents/GitHub"
    );
    assert_eq!(cwd_of("~/a/./b/../c//d/").unwrap(), "/home/example/a/c/d");
    assert_eq!(cwd_of("~/../../..").unwrap(), "/");
    // An absolute path is taken as written.
    assert_eq!(cwd_of("/repo/../x/").unwrap(), "/repo/../x/");
    for refused in ["Documents/GitHub", "~other/Documents", "", "/repo\u{85}"] {
        assert_eq!(
            cwd_of(refused).unwrap_err().code,
            ErrorCode::InvalidRequest,
            "{refused:?}"
        );
    }
    // With no absolute home to expand against, a home-relative cwd is refused.
    let without_home = parse_request(
        &request(json!({
            "type": "tab_create", "server_epoch": EPOCH, "workspace_id": "$1", "cwd": "~/x"
        })),
        "",
    );
    assert_eq!(without_home.unwrap_err().code, ErrorCode::InvalidRequest);
}

#[test]
fn input_data_must_be_nonempty_canonical_padded_base64_within_the_bound() {
    let input = |data: Value| {
        parse_request(
            &request(json!({
                "type": "pane_paste", "server_epoch": EPOCH, "subscription_id": SUBSCRIPTION,
                "pane_id": "%7", "data": data
            })),
            HOME,
        )
    };
    // 256 KiB is 87,381 whole groups of three bytes and one byte more.
    let largest = "A".repeat(256 * 1024 / 3 * 4) + "AA==";
    assert!(input(json!(largest)).is_ok());
    for refused in [
        json!(""),
        json!("aGVsbG8K="),
        json!("aGVsbG8"),
        json!("AB=="),
        json!("aGVs bG8K"),
        json!("aGVs-G8K"),
        json!(5),
        json!("A".repeat(256 * 1024 / 3 * 4 + 4)),
    ] {
        assert_eq!(
            input(refused.clone()).unwrap_err().code,
            ErrorCode::InvalidRequest,
            "{refused}"
        );
    }
}

#[test]
fn refusals_carry_the_node_helpers_code_and_request_id() {
    let id = Some("request-1".to_owned());
    let cases: Vec<(String, ErrorCode, Option<String>)> = vec![
        ("{".into(), ErrorCode::InvalidJson, None),
        ("[]".into(), ErrorCode::InvalidRequest, None),
        ("null".into(), ErrorCode::InvalidRequest, None),
        (
            json!({"protocol": "stdio-tmux", "version": 2, "type": "attach"}).to_string(),
            ErrorCode::InvalidRequest,
            None,
        ),
        (
            json!({"protocol": "stdio-tmux", "version": 2, "type": "attach", "request_id": ""})
                .to_string(),
            ErrorCode::InvalidRequest,
            None,
        ),
        (
            json!({"protocol": "stdio-tmux", "version": 2, "type": "attach",
                   "request_id": "r".repeat(129)})
            .to_string(),
            ErrorCode::InvalidRequest,
            None,
        ),
        (
            json!({"protocol": "stdio-tmux", "version": 2, "type": "attach",
                   "request_id": "a\u{0}b"})
            .to_string(),
            ErrorCode::InvalidRequest,
            None,
        ),
        (
            request(json!({"version": 1, "type": "attach"})),
            ErrorCode::UnsupportedProtocol,
            id.clone(),
        ),
        (
            request(json!({"protocol": "stdio-agent-chat", "type": "attach"})),
            ErrorCode::UnsupportedProtocol,
            id.clone(),
        ),
        (
            request(json!({"type": "detach", "columns": 1})),
            ErrorCode::UnsupportedRequest,
            id.clone(),
        ),
        (
            request(json!({})),
            ErrorCode::UnsupportedRequest,
            id.clone(),
        ),
        (
            request(json!({"type": "attach", "columns": 120})),
            ErrorCode::InvalidRequest,
            id.clone(),
        ),
        (
            request(json!({"type": "attach", "accept_pane_reset_chunks": 1})),
            ErrorCode::InvalidRequest,
            id.clone(),
        ),
        (
            request(json!({"type": "refresh", "server_epoch": "E".repeat(42)})),
            ErrorCode::InvalidRequest,
            id.clone(),
        ),
        (
            request(json!({"type": "refresh", "server_epoch": format!("{}=", "E".repeat(42))})),
            ErrorCode::InvalidRequest,
            id.clone(),
        ),
        (
            request(json!({"type": "pane_close", "server_epoch": EPOCH, "pane_id": "%01"})),
            ErrorCode::InvalidRequest,
            id.clone(),
        ),
        (
            request(json!({"type": "workspace_rename", "server_epoch": EPOCH,
                           "workspace_id": "$1", "title": "   "})),
            ErrorCode::InvalidRequest,
            id.clone(),
        ),
        (
            request(json!({"type": "pane_native_title", "server_epoch": EPOCH,
                           "pane_id": "%3", "title": "bad\nname"})),
            ErrorCode::InvalidRequest,
            id.clone(),
        ),
        (
            request(
                json!({"type": "pane_create", "server_epoch": EPOCH, "tab_id": "@2",
                           "split": "vertical", "split_percent": 100}),
            ),
            ErrorCode::InvalidRequest,
            id.clone(),
        ),
        (
            request(
                json!({"type": "tab_layout", "server_epoch": EPOCH, "workspace_id": "$1",
                           "tab_id": "@2", "layout": "custom"}),
            ),
            ErrorCode::InvalidRequest,
            id.clone(),
        ),
        (
            request(json!({"type": "tab_synchronize", "server_epoch": EPOCH,
                           "workspace_id": "$1", "tab_id": "@2", "enabled": 1})),
            ErrorCode::InvalidRequest,
            id.clone(),
        ),
        (
            request(
                json!({"type": "pane_capture", "server_epoch": EPOCH, "pane_id": "%3",
                           "line_count": 2001}),
            ),
            ErrorCode::InvalidRequest,
            id.clone(),
        ),
        (
            request(
                json!({"type": "client_resize", "server_epoch": EPOCH, "pane_id": "%3",
                           "subscription_id": SUBSCRIPTION, "columns": 0, "rows": 5}),
            ),
            ErrorCode::InvalidRequest,
            id.clone(),
        ),
    ];
    for (line, code, request_id) in cases {
        let (actual_code, actual_id, _) = refusal(&line);
        assert_eq!((actual_code, actual_id), (code, request_id), "{line}");
    }
}

#[test]
fn the_first_field_that_breaks_a_rule_names_the_refusal() {
    let (_, _, unexpected) = refusal(&request(json!({
        "type": "pane_select", "server_epoch": EPOCH, "pane_id": "%9",
        "socket_path": "/tmp/attacker"
    })));
    assert_eq!(unexpected, "unexpected request field: socket_path");

    let (_, _, first) = refusal(&request(json!({
        "type": "pane_move", "server_epoch": EPOCH, "source_workspace_id": "dev",
        "source_tab_id": "@2", "pane_id": "%3", "destination_workspace_id": "$6",
        "destination_tab_id": "nope", "target_pane_id": "%8", "split": "vertical"
    })));
    assert_eq!(
        first,
        "source_workspace_id must be an exact tmux session ID"
    );

    let (_, _, missing) = refusal(&request(
        json!({"type": "pane_close", "server_epoch": EPOCH}),
    ));
    assert_eq!(missing, "pane_id is invalid");
}
