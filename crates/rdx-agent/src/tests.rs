//! The server as an agent meets it: JSON-RPC lines in, lines out, against a fake session at
//! the crate's own `Driver` boundary and a clock that moves only when something waits.

mod drag;
mod fake;
mod native;

use std::collections::BTreeSet;

use serde_json::{json, Value};

use crate::driver::{Button, ConnectRequest, HostPlatformKind, HostView, NamedDevice, Unnamed};
use fake::{picture, Event, FirstGrant, Harness, Matcher, FAKE_NOTE, LISTED_APP};

const MAC: Option<HostPlatformKind> = Some(HostPlatformKind::MacOs);

fn key_events(pairs: &[(u16, bool)]) -> Vec<Event> {
    pairs
        .iter()
        .map(|&(usage, is_down)| Event::Key(usage, is_down))
        .collect()
}

fn press(usage: u16) -> [(u16, bool); 2] {
    [(usage, true), (usage, false)]
}

#[test]
fn the_server_answers_requests_only_and_says_what_it_could_not_read() {
    let harness = Harness::new(MAC);
    let replies = harness.exchange(&[
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "this is not json",
        r#"{"jsonrpc":"2.0","id":"two","method":"resources/list"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#,
    ]);

    assert_eq!(replies.len(), 4, "{replies:#?}");
    let initialized = &replies[0];
    assert_eq!(initialized["id"], 1);
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(initialized["result"]["serverInfo"]["name"], "rdx");
    assert!(initialized["result"]["capabilities"]["tools"].is_object());
    let instructions = initialized["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("untrusted"), "{instructions}");
    assert_eq!(replies[1]["error"]["code"], -32700);
    assert!(replies[1]["id"].is_null());
    assert_eq!(replies[2]["id"], "two");
    assert_eq!(replies[2]["error"]["code"], -32601);
    assert_eq!(replies[3]["id"], 3);
    assert_eq!(replies[3]["result"], json!({}));
    // The end of input closes the session.
    assert_eq!(harness.events(), vec![Event::Disconnect]);
}

#[test]
fn the_tool_table_offers_every_tool_of_the_design_with_an_object_schema() {
    let harness = Harness::new(MAC);
    let replies = harness.exchange(&[r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#]);
    let tools = replies[0]["result"]["tools"].as_array().unwrap();
    let names: BTreeSet<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    let expected: BTreeSet<&str> = [
        "list_hosts",
        "list_apps",
        "connect",
        "session_info",
        "disconnect",
        "screenshot",
        "wait_for_screen",
        "click",
        "move",
        "drag",
        "scroll",
        "key",
        "type_text",
        "clipboard_write",
        "clipboard_read",
        "list_displays",
        "select_display",
        "native_screenshot",
    ]
    .into_iter()
    .collect();
    assert_eq!(names, expected);
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        assert!(tool["description"].as_str().is_some_and(|d| !d.is_empty()));
    }
}

#[test]
fn an_unknown_tool_is_a_protocol_error_and_a_failing_tool_is_a_result() {
    let harness = Harness::new(MAC);
    let replies = harness.exchange(&[
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"format_disk","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"click","arguments":{"y":1}}}"#,
    ]);
    assert_eq!(replies[0]["error"]["code"], -32602);
    assert_eq!(replies[1]["result"]["isError"], true);
    assert_eq!(harness.events(), vec![Event::Disconnect]);
}

/// Agent control turned off while the server runs stops the agent at its next call: the
/// call reaches no host, closes the session the server held, says the owner's sentence and
/// is logged as refused; every call after it is refused the same way.
#[test]
fn a_call_after_agent_control_was_turned_off_is_refused_and_closes_the_session() {
    let harness = Harness::new(MAC);
    harness.know("desk");
    harness.allow(&["desk"]);
    harness.show(0, picture(1, 1280, 800, |_, _| [0, 0, 0, 255]));
    let off = "Agent control is off on this computer.";
    harness.turn_off_after(2, off);
    let results = harness.call(&[
        ("connect", json!({"host": "desk"})),
        ("click", json!({"x": 10, "y": 10})),
        ("click", json!({"x": 20, "y": 20})),
        ("key", json!({"combo": "enter"})),
    ]);
    assert!(!Harness::is_error(&results[0]), "{}", results[0]);
    assert!(!Harness::is_error(&results[1]), "{}", results[1]);
    for refused in &results[2..] {
        assert!(Harness::is_error(refused), "{refused}");
        assert_eq!(Harness::text(refused), off);
    }
    let events = harness.events();
    let clicks = events
        .iter()
        .filter(|event| matches!(event, Event::Button(..)))
        .count();
    assert_eq!(
        clicks, 2,
        "only the first click's press and release: {events:?}"
    );
    assert!(!events.iter().any(|event| matches!(event, Event::Key(..))));
    let first_click = events.iter().position(|e| matches!(e, Event::Button(..)));
    let closed = events.iter().position(|e| *e == Event::Disconnect);
    assert!(first_click < closed, "{events:?}");
    // Each refusal closes whatever session there is, before the end of input does.
    assert_eq!(
        events.iter().filter(|e| **e == Event::Disconnect).count(),
        3
    );
    let log = std::fs::read_to_string(harness.settings().join("agent-mcp-log.jsonl")).unwrap();
    let outcomes: Vec<String> = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["outcome"].to_string())
        .collect();
    assert_eq!(outcomes, [r#""ok""#, r#""ok""#, r#""error""#, r#""error""#]);
}

/// A refusal closes the session the server holds also where the action log can no longer be
/// opened, so the call cannot be logged: turning agent control off lets go of the host
/// whatever became of the log.
#[test]
fn a_refusal_closes_the_session_also_when_the_log_cannot_be_opened() {
    let harness = Harness::new(MAC);
    harness.know("desk");
    harness.allow(&["desk"]);
    harness.show(0, picture(1, 1280, 800, |_, _| [0, 0, 0, 255]));
    harness.turn_off_after(2, "Agent control is off on this computer.");
    harness.lose_log_at_call(1);
    let results = harness.call(&[
        ("connect", json!({"host": "desk"})),
        ("click", json!({"x": 10, "y": 10})),
        ("key", json!({"combo": "enter"})),
    ]);
    assert!(!Harness::is_error(&results[0]), "{}", results[0]);
    assert!(Harness::is_error(&results[2]), "{}", results[2]);
    let events = harness.events();
    assert!(!events.iter().any(|event| matches!(event, Event::Key(..))));
    // The refusal closes the session, before the end of input does.
    assert_eq!(
        events.iter().filter(|e| **e == Event::Disconnect).count(),
        2,
        "{events:?}"
    );
}

/// The hosts every `connect` reached, in order.
fn connected_hosts(harness: &Harness) -> Vec<String> {
    harness
        .events()
        .into_iter()
        .filter_map(|event| match event {
            Event::Connect(request) => Some(request.host),
            _ => None,
        })
        .collect()
}

/// The allowlist is read before anything is asked of the host the agent named, so a missing
/// or unreadable one refuses without a lookup, and says which file to write.
#[test]
fn connect_without_a_readable_allowlist_refuses_before_any_lookup() {
    let harness = Harness::new(MAC);
    let file = harness.settings().join("agent-mcp.json");
    let file = file.display().to_string();
    harness.know("desk");

    let missing = harness.call(&[("connect", json!({"host": "desk"}))]);
    assert!(Harness::is_error(&missing[0]));
    assert!(Harness::text(&missing[0]).contains(&file));

    std::fs::write(harness.settings().join("agent-mcp.json"), "{not json").unwrap();
    let unreadable = harness.call(&[("connect", json!({"host": "desk"}))]);
    assert!(Harness::is_error(&unreadable[0]));
    assert!(Harness::text(&unreadable[0]).contains(&file));
    assert_eq!(harness.named_asks(), 0);
    assert!(connected_hosts(&harness).is_empty());
}

/// `connect` joins what the directory says the agent's text names, never the text itself,
/// and only where the allowlist allows that device's row. Text that names no device or more
/// than one is refused in words that name the allowlist; a directory's own refusal is told as
/// it said it.
#[test]
fn connect_joins_only_the_one_device_the_allowlist_allows() {
    let harness = Harness::new(MAC);
    let file = harness.settings().join("agent-mcp.json");
    let file = file.display().to_string();
    harness.allow(&["Desk"]);
    let device = |name: &str, join: &str| NamedDevice {
        row: json!({"name": name, "join_target": join}),
        join: join.into(),
    };
    harness.name("desk", Ok(device("Desk", "192.0.2.7")));
    harness.name("lab", Ok(device("Lab", "192.0.2.8")));
    harness.name("twice", Err(Unnamed::Ambiguous));
    let said = "tailscale:n1 is a Tailscale machine's row: connect by its join_target.";
    harness.name("tailscale:n1", Err(Unnamed::Refused(said.into())));
    harness.show(0, picture(1, 1280, 800, |_, _| [0, 0, 0, 255]));
    let results = harness.call(&[
        ("connect", json!({"host": "lab"})),
        ("connect", json!({"host": "nowhere"})),
        ("connect", json!({"host": "twice"})),
        ("connect", json!({"host": "tailscale:n1"})),
        ("connect", json!({"host": "desk"})),
    ]);
    for refused in &results[..3] {
        assert!(Harness::is_error(refused), "{refused}");
        assert!(Harness::text(refused).contains(&file), "{refused}");
    }
    assert!(Harness::is_error(&results[3]), "{}", results[3]);
    assert_eq!(Harness::text(&results[3]), said);
    assert!(!Harness::is_error(&results[4]), "{}", results[4]);
    assert_eq!(connected_hosts(&harness), ["192.0.2.7"]);
    let request = harness.events().into_iter().find_map(|event| match event {
        Event::Connect(request) => Some(request),
        _ => None,
    });
    let request = request.unwrap();
    assert_eq!((request.width, request.height), (1280, 800));
}

/// A connect whose session could not be made starts its error with its kind, so an agent can
/// tell a host worth connecting to again in a few seconds from one it would wait on in vain;
/// the four kinds an agent could retry wrongly add what to do, and every other kind says its
/// word alone. A refusal before any session, as of a host that names no device, has no word
/// (`connect_joins_only_the_one_device_the_allowlist_allows`).
#[test]
fn a_connect_that_made_no_session_says_its_kind_first() {
    use crate::driver::DriverErrorKind::*;
    use rdx_words::agent::connect as words;
    let advised = |word: &str, advice: &str| format!("{word}: The call failed. {advice}");
    let cases = [
        (Busy, advised("busy", words::BUSY)),
        (InUse, advised("in_use", words::IN_USE)),
        (Unreachable, advised("unreachable", words::UNREACHABLE)),
        (Blocked, advised("blocked", words::BLOCKED)),
        (Refused, "refused: The call failed.".to_owned()),
        (Unavailable, "unavailable: The call failed.".to_owned()),
        (Invalid, "invalid: The call failed.".to_owned()),
        (NoInput, "no_input: The call failed.".to_owned()),
        (Local, "local: The call failed.".to_owned()),
        (Failed, "failed: The call failed.".to_owned()),
        (Timeout, "timeout: The call failed.".to_owned()),
        (NotConnected, "not_connected: The call failed.".to_owned()),
    ];
    for (kind, expected) in cases {
        let harness = Harness::new(MAC);
        harness.allow(&["desk"]);
        harness.know("desk");
        harness.fail_as(|event| matches!(event, Event::Connect(_)), 1, kind);
        let results = harness.call(&[("connect", json!({"host": "desk"}))]);
        assert!(Harness::is_error(&results[0]), "{kind:?}: {}", results[0]);
        assert_eq!(Harness::text(&results[0]), expected, "{kind:?}");
    }
}

/// One rule decides which rows the allowlist allows, for `list_hosts` to mark and for
/// `connect` to admit, so the two never disagree: a row's name exactly as listed, case
/// included, since two machines' names may differ only in it; its id; its join target, also
/// as the same address written another way; and for a Tailscale machine any of its
/// addresses, since the list's join target is whichever one answered. A row with no join
/// target is never allowed, so a row marked allowed is one `connect` can join.
#[test]
fn list_hosts_and_connect_allow_the_same_rows() {
    let tailscale = |join_target: &str| {
        json!({"id": "tailscale:n1", "name": "Desk", "join_target": join_target,
            "source": "tailscale", "addresses": ["192.0.2.7", "2001:db8::7"]})
    };
    let lan = json!({"id": "lan:0707", "name": "192.0.2.9", "join_target": "192.0.2.9",
        "source": "paired_lan", "addresses": ["192.0.2.9"]});
    let unjoinable = json!({"name": "Spare", "join_target": null, "source": "paired_lan",
        "addresses": ["192.0.2.10"]});
    let unnamed = json!({"name": "", "join_target": null});
    let unjoined = json!({"id": "paired:0a0b", "name": "Den", "join_target": null});
    let cases = [
        (vec!["Desk"], tailscale("192.0.2.7"), true),
        (vec![" Desk "], tailscale("192.0.2.7"), true),
        (vec!["desk"], tailscale("192.0.2.7"), false),
        (vec!["DESK"], tailscale("192.0.2.7"), false),
        (vec!["tailscale:n1"], tailscale("192.0.2.7"), true),
        (vec!["TAILSCALE:N1"], tailscale("192.0.2.7"), false),
        (vec!["2001:db8::7"], tailscale("192.0.2.7"), true),
        (vec!["192.0.2.7"], tailscale("2001:db8::7"), true),
        (vec!["2001:db8:0:0::7"], tailscale("2001:db8::7"), true),
        (vec!["192.0.2.8"], tailscale("192.0.2.7"), false),
        (vec!["lan:0707"], lan.clone(), true),
        (vec!["192.0.2.9"], lan, true),
        (vec!["192.0.2.10"], unjoinable, false),
        (vec!["", " "], unnamed, false),
        (vec!["Den", "paired:0a0b"], unjoined, false),
    ];
    for (entries, row, is_allowed) in cases {
        let harness = Harness::new(MAC);
        harness.allow(&entries);
        harness.set_hosts(json!({"devices": [row.clone()]}));
        let join = "joined".to_owned();
        harness.name("it", Ok(NamedDevice { row, join }));
        let results = harness.call(&[
            ("list_hosts", json!({})),
            ("connect", json!({"host": "it"})),
        ]);
        let listed: Value = serde_json::from_str(&Harness::text(&results[0])).unwrap();
        let marked = &listed["devices"][0]["allowed"];
        assert_eq!(marked, &json!(is_allowed), "{entries:?} {listed}");
        let is_admitted = !Harness::is_error(&results[1]);
        assert_eq!(is_admitted, is_allowed, "{entries:?} {}", results[1]);
    }
}

/// `list_hosts` names the allowlist file, so the agent can tell the owner which file to
/// write before it tries a `connect`. While the file cannot be used it also says why, and
/// every row is refused; a file that reads fine gives no such reason.
#[test]
fn list_hosts_names_the_allowlist_and_why_it_allows_nothing() {
    let harness = Harness::new(MAC);
    harness.set_hosts(json!({"schema_version": 2, "devices": [
        {"name": "Desk", "join_target": "desk.example.invalid", "status": "available"},
        {"name": "Lab", "join_target": "192.0.2.7", "status": "offline"},
    ]}));
    let file = harness.settings().join("agent-mcp.json");
    let file = file.display().to_string();

    let results = harness.call(&[("list_hosts", json!({}))]);
    let missing: Value = serde_json::from_str(&Harness::text(&results[0])).unwrap();
    assert_eq!(missing["allowlist"], json!(file));
    let problem = missing["allowlist_problem"].as_str().unwrap();
    assert!(problem.contains(&file), "{problem}");
    assert!(missing["devices"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["allowed"] == json!(false)));

    harness.allow(&["Desk"]);
    let results = harness.call(&[("list_hosts", json!({}))]);
    let listed: Value = serde_json::from_str(&Harness::text(&results[0])).unwrap();
    assert_eq!(listed["allowlist"], json!(file));
    assert!(listed.get("allowlist_problem").is_none(), "{listed}");
}

/// `list_hosts` asks the directory for the RDX hosts unless the agent passes `all: true`, and
/// an argument that is not a boolean, or not one of its arguments, is refused before the
/// directory is asked.
#[test]
fn list_hosts_asks_for_the_rdx_hosts_unless_all_is_true() {
    let harness = Harness::new(MAC);
    harness.set_hosts(json!({"devices": []}));
    let results = harness.call(&[
        ("list_hosts", json!({})),
        ("list_hosts", json!({"all": false})),
        ("list_hosts", json!({"all": true})),
        ("list_hosts", json!({"all": "yes"})),
        ("list_hosts", json!({"every": true})),
    ]);
    assert_eq!(
        harness.list_views(),
        [HostView::Hosts, HostView::Hosts, HostView::All]
    );
    for answered in &results[..3] {
        assert!(!Harness::is_error(answered), "{answered}");
    }
    for refused in &results[3..] {
        assert!(Harness::is_error(refused), "{refused}");
        let said = Harness::text(refused);
        assert!(
            said.starts_with("Invalid arguments for list_hosts"),
            "{said}"
        );
    }
}

/// Where the directory joins `desk`: not the text, so a test sees which of them reaches the
/// directory's application questions and the session.
const DESK_JOIN: &str = "192.0.2.7";

/// An allowlist that names `desk`, which the directory knows by that name and joins at
/// [`DESK_JOIN`], and `lab`, a device the directory knows that the allowlist does not name.
fn allow_desk(harness: &Harness) {
    harness.allow(&["desk"]);
    let row = json!({"name": "desk", "join_target": DESK_JOIN});
    let join = DESK_JOIN.to_owned();
    harness.name("desk", Ok(NamedDevice { row, join }));
    harness.know("lab");
}

/// The Connect events of a run, in order.
fn connects(harness: &Harness) -> Vec<ConnectRequest> {
    harness
        .events()
        .into_iter()
        .filter_map(|event| match event {
            Event::Connect(request) => Some(request),
            _ => None,
        })
        .collect()
}

/// What the agent typed is settled by the directory for the device admitted, asked at that
/// device's join and not at the agent's text, and the session is asked for that application
/// at the window's own size: 0 by 0, which only an application named without a size gets.
/// The answer says which application the picture shows.
#[test]
fn an_app_is_settled_by_the_directory_and_opens_at_the_windows_own_size() {
    let harness = Harness::new(MAC);
    allow_desk(&harness);
    let results = harness.call(&[("connect", json!({"host": "desk", "app": " Devices "}))]);
    assert!(!Harness::is_error(&results[0]), "{}", results[0]);
    assert_eq!(harness.app_asks(), [format!("{DESK_JOIN}/Devices")]);
    let [request] = &connects(&harness)[..] else {
        panic!("one connect expected");
    };
    assert_eq!(request.host, DESK_JOIN);
    assert_eq!(request.app.as_deref(), Some(LISTED_APP));
    assert_eq!((request.width, request.height), (0, 0));
    let answer: Value = serde_json::from_str(&Harness::text(&results[0])).unwrap();
    assert_eq!(answer["app"], LISTED_APP);
}

/// A size the agent names is a box for the window, and the range check holds for it: 0 can
/// only come from the application default, never from the agent.
#[test]
fn an_app_with_a_size_is_fitted_into_that_box_and_never_asks_for_zero() {
    let harness = Harness::new(MAC);
    allow_desk(&harness);
    let results = harness.call(&[
        ("connect", json!({"host": "desk", "app": "x", "width": 900})),
        (
            "connect",
            json!({"host": "desk", "app": "x", "width": 640, "height": 480}),
        ),
        ("connect", json!({"host": "desk", "app": "x", "width": 0})),
    ]);
    assert!(!Harness::is_error(&results[0]), "{}", results[0]);
    assert!(!Harness::is_error(&results[1]), "{}", results[1]);
    assert!(Harness::is_error(&results[2]), "{}", results[2]);
    let opened = connects(&harness);
    assert!(opened
        .iter()
        .all(|request| request.app.as_deref() == Some(LISTED_APP)));
    let sizes: Vec<(u16, u16)> = opened
        .iter()
        .map(|request| (request.width, request.height))
        .collect();
    assert_eq!(sizes, [(900, 800), (640, 480)]);
}

/// A session without an application asks the directory nothing about applications and names
/// none to the driver.
#[test]
fn a_connect_without_an_app_shows_the_desktop() {
    let harness = Harness::new(MAC);
    allow_desk(&harness);
    let results = harness.call(&[("connect", json!({"host": "desk"}))]);
    assert!(!Harness::is_error(&results[0]), "{}", results[0]);
    assert!(harness.app_asks().is_empty());
    assert_eq!(connects(&harness)[0].app, None);
    let answer: Value = serde_json::from_str(&Harness::text(&results[0])).unwrap();
    assert!(answer.get("app").is_none(), "{answer}");
}

/// Nothing of an application is asked of the host or the directory, and nothing is joined,
/// for an application that names nothing, for a display together with it (a window is shown
/// on whichever display it is on), and for a host the allowlist does not name.
#[test]
fn an_app_that_names_nothing_or_comes_with_a_display_or_to_an_unlisted_host_opens_nothing() {
    let harness = Harness::new(MAC);
    allow_desk(&harness);
    let long = "a".repeat(256);
    let results = harness.call(&[
        ("connect", json!({"host": "desk", "app": "  "})),
        ("connect", json!({"host": "desk", "app": long})),
        ("connect", json!({"host": "desk", "app": "x", "display": 1})),
        ("connect", json!({"host": "lab", "app": "x"})),
    ]);
    for refused in &results {
        assert!(Harness::is_error(refused), "{refused}");
    }
    assert_eq!(
        Harness::text(&results[0]),
        "app is an id or a name that list_apps shows"
    );
    assert!(Harness::text(&results[2]).contains("display"));
    assert!(Harness::text(&results[3]).starts_with("lab is not allowed"));
    assert!(harness.app_asks().is_empty());
    assert!(connects(&harness).is_empty());
}

/// A size out of range is refused before the directory is asked about the application.
#[test]
fn a_size_out_of_range_with_an_app_asks_the_directory_nothing() {
    let harness = Harness::new(MAC);
    allow_desk(&harness);
    let results = harness.call(&[(
        "connect",
        json!({"host": "desk", "app": "Devices", "width": 10, "height": 10}),
    )]);
    assert!(Harness::is_error(&results[0]), "{}", results[0]);
    assert!(Harness::text(&results[0]).contains("width and height"));
    assert!(harness.app_asks().is_empty());
    assert!(connects(&harness).is_empty());
}

/// Where the directory will not settle the application (the host cannot be reached, a name the
/// host does not list), the agent is told that in its words and nothing is joined.
#[test]
fn an_app_the_directory_refuses_is_refused_in_its_words_and_joins_nothing() {
    let harness = Harness::new(MAC);
    allow_desk(&harness);
    let said = "The host could not be reached to list its applications.";
    harness.refuse_apps(said);
    let results = harness.call(&[("connect", json!({"host": "desk", "app": "Devices"}))]);
    assert!(Harness::is_error(&results[0]), "{}", results[0]);
    assert_eq!(Harness::text(&results[0]), said);
    assert!(connects(&harness).is_empty());
}

/// `list_apps` admits as `connect` does: a host the allowlist does not allow, and text that
/// names no device or more than one, are refused naming the allowlist with nothing asked of
/// any host. An admitted device's list is asked at its join, not at the agent's text, and
/// shown as it is, and the session is not touched.
#[test]
fn list_apps_shows_an_allowed_hosts_list_and_asks_nothing_of_a_host_not_named() {
    let harness = Harness::new(MAC);
    allow_desk(&harness);
    harness.name("twice", Err(Unnamed::Ambiguous));
    let listing = json!({"apps": [{"id": "com.apple.dt.Devices", "name": "Devices",
        "running": true}], "has_more": false});
    harness.set_apps(listing.clone());
    let results = harness.call(&[
        ("list_apps", json!({"host": "lab"})),
        ("list_apps", json!({"host": "nowhere"})),
        ("list_apps", json!({"host": "twice"})),
        ("list_apps", json!({"host": "desk"})),
    ]);
    let file = harness.settings().join("agent-mcp.json");
    let file = file.display().to_string();
    assert!(Harness::text(&results[0]).starts_with("lab is not allowed"));
    for refused in &results[..3] {
        assert!(Harness::is_error(refused), "{refused}");
        assert!(Harness::text(refused).contains(&file), "{refused}");
    }
    assert!(!Harness::is_error(&results[3]), "{}", results[3]);
    let shown: Value = serde_json::from_str(&Harness::text(&results[3])).unwrap();
    assert_eq!(shown, listing);
    assert_eq!(harness.app_asks(), [DESK_JOIN]);
    // Only the end of input closed the session: no tool of the list touched it.
    assert_eq!(harness.events(), vec![Event::Disconnect]);
}

#[test]
fn a_click_lands_where_the_downscaled_screenshot_showed_it() {
    let harness = Harness::new(MAC);
    harness.show(0, picture(1, 2560, 1600, |_, _| [10, 20, 30, 255]));
    let results = harness.call(&[
        ("screenshot", json!({})),
        ("click", json!({"x": 640, "y": 400, "screenshot": true})),
        ("click", json!({"x": 1280, "y": 0})),
    ]);

    let (width, height, _) = Harness::png(&results[0]);
    assert_eq!((width, height), (1280, 800));
    let described: Value = serde_json::from_str(&Harness::text(&results[0])).unwrap();
    assert_eq!(described["width"], 1280);
    assert_eq!(described["picture_width"], 2560);
    assert_eq!(described["picture_height"], 1600);
    assert_eq!(described["frame_id"], 1);
    // An agent reads a field that is always null as a fact about the screen.
    let mut named: Vec<&str> = described
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    named.sort_unstable();
    assert_eq!(
        named,
        [
            "frame_id",
            "height",
            "picture_height",
            "picture_width",
            "width"
        ]
    );

    assert!(!Harness::is_error(&results[1]), "{}", results[1]);
    assert_eq!(Harness::png(&results[1]).0, 1280);
    assert_eq!(
        harness.input_events(),
        vec![
            Event::Pointer(32768, 32768),
            Event::Button(Button::Primary, true, 32768, 32768),
            Event::Button(Button::Primary, false, 32768, 32768),
        ]
    );
    // One past the image's right edge is refused and sends nothing.
    assert!(Harness::is_error(&results[2]));
    assert!(Harness::text(&results[2]).contains("outside"));
}

/// What a screenshot asks for holds for that screenshot only: the next one, and an action's
/// own, are the 1280-pixel PNG the schema names as the default. Settings that carried over
/// would answer an agent that names none with a JPEG of another size.
#[test]
fn a_screenshot_that_names_no_settings_is_the_default_whatever_came_before() {
    let harness = Harness::new(MAC);
    harness.show(0, picture(1, 2560, 1600, |_, _| [10, 20, 30, 255]));
    let small_jpeg = json!({"max_edge": 640, "format": "jpeg"});
    let results = harness.call(&[
        ("screenshot", small_jpeg.clone()),
        ("screenshot", json!({})),
        ("screenshot", small_jpeg),
        ("move", json!({"x": 10, "y": 10, "screenshot": true})),
    ]);

    let mime_type = |result: &Value| {
        let content = result["content"].as_array().unwrap();
        let image = content.iter().find(|item| item["type"] == "image").unwrap();
        image["mimeType"].clone()
    };
    assert_eq!(mime_type(&results[0]), "image/jpeg");
    assert_eq!(mime_type(&results[2]), "image/jpeg");
    assert_eq!(Harness::png(&results[1]).0, 1280);
    assert_eq!(Harness::png(&results[3]).0, 1280);
}

#[test]
fn a_downscaled_screenshot_keeps_a_line_one_picture_pixel_wide() {
    let harness = Harness::new(MAC);
    // A 2:1 downscale that picked pixels would drop every other picture column, and this one
    // with it; one that averages shows it grey.
    harness.show(
        0,
        picture(1, 2560, 1600, |x, _| {
            if x == 1001 {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 255]
            }
        }),
    );
    let results = harness.call(&[("screenshot", json!({}))]);

    let (width, _, pixels) = Harness::png(&results[0]);
    let at = |x: usize| &pixels[(10 * width as usize + x) * 3..][..3];
    assert_eq!(at(500), [127, 127, 127]);
    assert_eq!(at(499), [0, 0, 0]);
    assert_eq!(at(501), [0, 0, 0]);
}

#[test]
fn regions_are_in_the_full_screenshots_pixels_and_points_in_the_last_ones() {
    let harness = Harness::new(MAC);
    let is_marked = |x: u32, y: u32| (200..204).contains(&x) && (100..104).contains(&y);
    harness.show(
        0,
        picture(7, 2560, 1600, |x, y| {
            if is_marked(x, y) {
                [255, 0, 0, 255]
            } else {
                [0, 0, 0, 255]
            }
        }),
    );
    // In the 1280x800 full screenshot's pixels: picture pixels 200..600 by 100..300.
    let region = json!({"region": {"x": 100, "y": 50, "w": 200, "h": 100}});
    let results = harness.call(&[
        ("screenshot", json!({})),
        ("screenshot", region.clone()),
        ("click", json!({"x": 0, "y": 0})),
        // The same region again, after a region: still measured in the full screenshot.
        ("screenshot", region),
        ("click", json!({"x": 2, "y": 2})),
        // 2000x200 pixels: picture pixels 0..2000 by 0..200, at full size.
        (
            "screenshot",
            json!({"region": {"x": 0, "y": 0, "w": 1000, "h": 100}, "max_edge": 4096}),
        ),
        // Inside that 2000-pixel image, but past the full screenshot's right edge.
        (
            "screenshot",
            json!({"region": {"x": 1250, "y": 0, "w": 100, "h": 10}}),
        ),
    ]);

    for index in [1, 3] {
        let (width, height, pixels) = Harness::png(&results[index]);
        assert_eq!((width, height), (400, 200), "screenshot {index}");
        let at = |x: usize, y: usize| &pixels[(y * width as usize + x) * 3..][..3];
        assert_eq!(at(0, 0), [255, 0, 0], "screenshot {index}");
        assert_eq!(at(3, 3), [255, 0, 0], "screenshot {index}");
        assert_eq!(at(10, 10), [0, 0, 0], "screenshot {index}");
    }
    // Points are pixels of the region image last returned: picture pixels 200,100 and
    // 202,102 of 2560x1600.
    let pointers: Vec<Event> = harness
        .input_events()
        .into_iter()
        .filter(|event| matches!(event, Event::Pointer(..)))
        .collect();
    assert_eq!(
        pointers,
        [Event::Pointer(5120, 4096), Event::Pointer(5171, 4178)]
    );
    assert_eq!(Harness::png(&results[5]).0, 2000);
    assert!(Harness::is_error(&results[6]), "{}", results[6]);
    assert!(
        Harness::text(&results[6]).contains("1280 by 800"),
        "{}",
        results[6]
    );
}

#[test]
fn a_combo_is_pressed_in_order_and_released_in_reverse() {
    let cases: [(&str, Vec<(u16, bool)>); 3] = [
        (
            "cmd+shift+4",
            vec![
                (0xe3, true),
                (0xe1, true),
                (0x21, true),
                (0x21, false),
                (0xe1, false),
                (0xe3, false),
            ],
        ),
        (
            "Ctrl+Alt+Delete",
            vec![
                (0xe0, true),
                (0xe2, true),
                (0x4c, true),
                (0x4c, false),
                (0xe2, false),
                (0xe0, false),
            ],
        ),
        ("/", press(0x38).to_vec()),
    ];
    for (combo, expected) in cases {
        let harness = Harness::new(MAC);
        let results = harness.call(&[("key", json!({"combo": combo}))]);
        assert!(!Harness::is_error(&results[0]), "{combo}: {}", results[0]);
        assert_eq!(harness.input_events(), key_events(&expected), "{combo}");
    }

    let harness = Harness::new(MAC);
    let results = harness.call(&[("key", json!({"combo": "cmd+nonsense"}))]);
    assert!(Harness::is_error(&results[0]));
    assert!(Harness::text(&results[0]).contains("nonsense"));
    assert!(harness.input_events().is_empty(), "nothing is pressed");
}

#[test]
fn type_text_types_ascii_as_keys_and_pastes_the_rest_with_the_hosts_chord() {
    let shifted_a = [(0xe1, true), (0x04, true), (0x04, false), (0xe1, false)];
    let typed: Vec<(u16, bool)> = [press(0x0b).as_slice(), &shifted_a, &press(0x28)].concat();
    let cases = [
        (MAC, "hA\n", "keys", key_events(&typed)),
        (
            MAC,
            "héllo",
            "paste",
            [
                vec![Event::ClipboardWrite("héllo".into())],
                key_events(&[(0xe3, true), (0x19, true), (0x19, false), (0xe3, false)]),
            ]
            .concat(),
        ),
        (
            Some(HostPlatformKind::Windows),
            "héllo",
            "paste",
            [
                vec![Event::ClipboardWrite("héllo".into())],
                key_events(&[(0xe0, true), (0x19, true), (0x19, false), (0xe0, false)]),
            ]
            .concat(),
        ),
    ];
    for (platform, text, method, expected) in cases {
        let harness = Harness::new(platform);
        let results = harness.call(&[("type_text", json!({"text": text}))]);
        assert!(!Harness::is_error(&results[0]), "{text}: {}", results[0]);
        assert!(Harness::text(&results[0]).contains(method), "{text}");
        assert_eq!(harness.input_events(), expected, "{text} on {platform:?}");
    }

    let harness = Harness::new(MAC);
    let results = harness.call(&[("type_text", json!({"text": "é", "method": "keys"}))]);
    assert!(Harness::is_error(&results[0]));
    assert!(harness.input_events().is_empty());
}

#[test]
fn type_keys_holds_shift_across_consecutive_shifted_characters() {
    let harness = Harness::new(MAC);
    let results = harness.call(&[("type_text", json!({"text": "aBCd", "method": "keys"}))]);
    assert!(!Harness::is_error(&results[0]), "{}", results[0]);
    let expected = key_events(&[
        (0x04, true),
        (0x04, false),
        (0xe1, true),
        (0x05, true),
        (0x05, false),
        (0x06, true),
        (0x06, false),
        (0xe1, false),
        (0x07, true),
        (0x07, false),
    ]);
    assert_eq!(harness.input_events(), expected);
}

#[test]
fn type_text_auto_pastes_long_ascii_when_clipboard_is_available_and_falls_back_otherwise() {
    let long_ascii = "a".repeat(65);
    let harness = Harness::new(MAC);
    harness.set_features(&["video", "input", "clipboard"]);
    let results = harness.call(&[("type_text", json!({"text": long_ascii}))]);
    assert!(!Harness::is_error(&results[0]), "{}", results[0]);
    assert!(
        Harness::text(&results[0]).contains("paste"),
        "{}",
        results[0]
    );
    assert_eq!(
        harness.input_events(),
        [
            vec![Event::ClipboardWrite(long_ascii.clone())],
            key_events(&[(0xe3, true), (0x19, true), (0x19, false), (0xe3, false)]),
        ]
        .concat()
    );

    let without_feature = Harness::new(MAC);
    without_feature.set_features(&["video", "input"]);
    let results = without_feature.call(&[("type_text", json!({"text": long_ascii}))]);
    assert!(!Harness::is_error(&results[0]), "{}", results[0]);
    assert!(
        Harness::text(&results[0]).contains("keys"),
        "{}",
        results[0]
    );
    assert!(!without_feature
        .input_events()
        .iter()
        .any(|event| matches!(event, Event::ClipboardWrite(_))));

    let unavailable = Harness::new(MAC);
    unavailable.fail_as(
        |event| matches!(event, Event::ClipboardWrite(_)),
        1,
        crate::DriverErrorKind::Unavailable,
    );
    let results = unavailable.call(&[("type_text", json!({"text": long_ascii}))]);
    assert!(!Harness::is_error(&results[0]), "{}", results[0]);
    assert!(
        Harness::text(&results[0]).contains("keys"),
        "{}",
        results[0]
    );
    assert_eq!(unavailable.input_events().len(), 65 * 2);

    let short_ascii = "a".repeat(64);
    let short_harness = Harness::new(MAC);
    short_harness.set_features(&["video", "input", "clipboard"]);
    let results = short_harness.call(&[("type_text", json!({"text": short_ascii}))]);
    assert!(!Harness::is_error(&results[0]), "{}", results[0]);
    assert!(
        Harness::text(&results[0]).contains("keys"),
        "{}",
        results[0]
    );
}

#[test]
fn the_action_log_is_private_and_never_holds_typed_or_clipboard_text() {
    let harness = Harness::new(MAC);
    harness.set_clipboard("clip-secret");
    harness.call(&[
        ("type_text", json!({"text": "secret words"})),
        ("clipboard_write", json!({"text": "hunter2"})),
        ("clipboard_read", json!({})),
        ("connect", json!({"host": "desk"})),
    ]);

    let path = harness.settings().join("agent-mcp-log.jsonl");
    let log = std::fs::read_to_string(&path).unwrap();
    for secret in ["secret words", "hunter2", "clip-secret"] {
        assert!(!log.contains(secret), "{secret} in {log}");
    }
    let lines: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let tools: Vec<&str> = lines.iter().map(|l| l["tool"].as_str().unwrap()).collect();
    assert_eq!(
        tools,
        ["type_text", "clipboard_write", "clipboard_read", "connect"]
    );
    assert_eq!(lines[0]["args"]["text"], json!({"chars": 12}));
    assert_eq!(lines[1]["args"]["text"], json!({"chars": 7}));
    assert_eq!(lines[0]["outcome"], "ok");
    assert_eq!(lines[3]["outcome"], "error");
    assert!(lines[3]["message"].as_str().is_some_and(|m| !m.is_empty()));
    let time = lines[0]["time"].as_str().unwrap();
    assert!(time.ends_with('Z') && time.contains('T'), "{time}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

fn shade(id: u64, value: u8) -> crate::driver::Frame {
    picture(id, 640, 400, move |_, _| [value, value, value, 255])
}

/// A picture of one shade with a block of another, as a window opening would draw.
fn with_block(id: u64, value: u8, block: (u32, u32)) -> crate::driver::Frame {
    picture(id, 640, 400, move |x, y| {
        let is_inside =
            (block.0..block.0 + 40).contains(&x) && (block.1..block.1 + 40).contains(&y);
        let v = if is_inside { 255 - value } else { value };
        [v, v, v, 255]
    })
}

#[test]
fn wait_for_screen_sees_a_change_but_not_encoding_noise() {
    // Noise of a few levels on every pixel is what re-encoding does to a still screen.
    let noisy = |id| {
        picture(id, 640, 400, |x, y| {
            let v = 100 + ((x + y) % 7) as u8;
            [v, v, v, 255]
        })
    };
    let cases = [
        (
            vec![(0, shade(1, 100)), (100, noisy(2))],
            json!({"until": "change", "timeout_ms": 2000}),
            false,
            None,
        ),
        (
            vec![
                (0, shade(1, 100)),
                (100, noisy(2)),
                (1000, with_block(3, 100, (300, 200))),
            ],
            json!({"until": "change", "timeout_ms": 2000}),
            true,
            Some(3),
        ),
        (
            vec![(0, shade(1, 100)), (500, with_block(2, 100, (300, 200)))],
            json!({"until": "change", "timeout_ms": 2000,
                "region": {"x": 0, "y": 0, "w": 100, "h": 100}}),
            false,
            None,
        ),
    ];
    for (index, (frames, args, is_expected, frame_id)) in cases.into_iter().enumerate() {
        let harness = Harness::new(MAC);
        for (at, frame) in frames {
            harness.show(at, frame);
        }
        let results = harness.call(&[("wait_for_screen", args)]);
        let answer: Value = serde_json::from_str(&Harness::text(&results[0])).unwrap();
        assert_eq!(answer["happened"], is_expected, "case {index}: {answer}");
        if let Some(id) = frame_id {
            assert_eq!(answer["frame_id"], id, "case {index}");
        }
    }
}

#[test]
fn wait_for_screen_is_stable_only_after_half_a_second_without_change() {
    let settling = vec![(0, shade(1, 10)), (200, shade(2, 90)), (400, shade(3, 170))];
    let busy: Vec<_> = (0..20)
        .map(|n| (n * 200, with_block(n + 1, 50, ((n as u32 * 30) % 600, 100))))
        .collect();
    let cases = [(settling, true, Some(3)), (busy, false, None)];
    for (index, (frames, is_expected, frame_id)) in cases.into_iter().enumerate() {
        let harness = Harness::new(MAC);
        for (at, frame) in frames {
            harness.show(at, frame);
        }
        let results = harness.call(&[(
            "wait_for_screen",
            json!({"until": "stable", "timeout_ms": 2000}),
        )]);
        let answer: Value = serde_json::from_str(&Harness::text(&results[0])).unwrap();
        assert_eq!(answer["happened"], is_expected, "case {index}: {answer}");
        if let Some(id) = frame_id {
            assert_eq!(answer["frame_id"], id, "case {index}");
            assert!(harness.now_ms() >= 900, "stable at {} ms", harness.now_ms());
        }
    }
}

/// A wait's timeout bounds the whole call, the picture it starts from included: a headed
/// window's screenshot takes its time, and the hardware run's waits ended seconds late.
#[test]
fn wait_for_screen_ends_by_its_timeout_counted_from_the_call() {
    for until in ["change", "stable"] {
        let harness = Harness::new(MAC);
        let busy: Vec<_> = (0..20)
            .map(|n| (n * 200, with_block(n + 1, 50, ((n as u32 * 30) % 600, 100))))
            .collect();
        let frames = if until == "change" {
            vec![(0, shade(1, 100))]
        } else {
            busy
        };
        for (at, frame) in frames {
            harness.show(at, frame);
        }
        harness.set_frame_cost(std::time::Duration::from_millis(1500));
        let results = harness.call(&[(
            "wait_for_screen",
            json!({"until": until, "timeout_ms": 2000}),
        )]);
        let answer: Value = serde_json::from_str(&Harness::text(&results[0])).unwrap();
        assert_eq!(answer["happened"], false, "{until}: {answer}");
        assert!(
            harness.now_ms() <= 2000,
            "{until}: ended at {} ms",
            harness.now_ms()
        );
    }
}

#[test]
fn a_drag_moves_no_faster_than_one_packet_per_16_ms() {
    let harness = Harness::new(MAC);
    harness.show(0, picture(1, 1000, 1000, |_, _| [0, 0, 0, 255]));
    let results = harness.call(&[(
        "drag",
        json!({"points": [{"x": 0, "y": 0}, {"x": 500, "y": 0}]}),
    )]);
    assert!(!Harness::is_error(&results[0]), "{}", results[0]);

    let timed = harness.timed_input_events();
    let (_, first) = &timed[0];
    assert_eq!(*first, Event::Pointer(0, 0));
    let (_, last) = timed.last().unwrap();
    assert_eq!(*last, Event::Button(Button::Primary, false, 32768, 0));
    let moves: Vec<_> = timed
        .iter()
        .filter(|(_, e)| matches!(e, Event::Pointer(..)))
        .collect();
    assert!(
        moves.len() > 2,
        "a drag passes through points between its ends"
    );
    for pair in moves.windows(2) {
        let gap = pair[1].0 - pair[0].0;
        assert!(gap.as_millis() >= 16, "{:?} then {:?}", pair[0], pair[1]);
    }
}

#[test]
fn a_message_that_is_no_json_rpc_2_request_is_refused_with_no_id() {
    let harness = Harness::new(MAC);
    let replies = harness.exchange(&[
        r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
        r#"{"id":7,"method":"ping"}"#,
        r#"{"jsonrpc":"1.0","id":8,"method":"tools/list"}"#,
    ]);
    assert_eq!(replies.len(), 3, "{replies:#?}");
    for reply in &replies {
        assert_eq!(reply["error"]["code"], -32600, "{reply}");
        assert!(reply["id"].is_null(), "{reply}");
        assert!(reply.get("result").is_none(), "{reply}");
    }
}

#[test]
fn typed_keys_leave_at_most_12_packets_in_any_round_trip() {
    // At most 16 reliable packets are in flight per round trip, so a faster pace queues on
    // the viewer until the lane gives up; an unknown round trip is taken as 250 ms.
    let cases = [(Some(200), 200), (None, 250)];
    let text = "The Quick Brown Fox, 42 times!\n".repeat(4);
    for (rtt_ms, window_ms) in cases {
        let harness = Harness::new(MAC);
        harness.set_rtt(rtt_ms.map(std::time::Duration::from_millis));
        let results = harness.call(&[("type_text", json!({"text": text, "method": "keys"}))]);
        assert!(!Harness::is_error(&results[0]), "{}", results[0]);

        let times: Vec<_> = harness
            .timed_input_events()
            .into_iter()
            .map(|(at, _)| at)
            .collect();
        assert!(times.len() > 200, "{} packets", times.len());
        let window = std::time::Duration::from_millis(window_ms);
        for (index, &start) in times.iter().enumerate() {
            let within = times[index..]
                .iter()
                .take_while(|&&at| at < start + window)
                .count();
            assert!(
                within <= 12,
                "{within} packets in {window_ms} ms from {start:?} at rtt {rtt_ms:?}"
            );
        }
    }
}

#[test]
fn an_action_that_fails_part_way_lets_go_of_what_it_pressed() {
    let is_key_4_down: Matcher = |e| matches!(e, Event::Key(0x21, true));
    let is_pointer: Matcher = |e| matches!(e, Event::Pointer(..));
    let is_button_down: Matcher = |e| matches!(e, Event::Button(_, true, ..));
    let centre = 32768;
    let cases = [
        (
            ("key", json!({"combo": "cmd+shift+4"})),
            (is_key_4_down, 1),
            key_events(&[(0xe3, true), (0xe1, true), (0xe1, false), (0xe3, false)]),
        ),
        (
            // The second step of the drag fails: the button still comes up where it ends.
            (
                "drag",
                json!({"points": [{"x": 0, "y": 0}, {"x": 500, "y": 0}]}),
            ),
            (is_pointer, 3),
            vec![
                Event::Pointer(0, 0),
                Event::Button(Button::Primary, true, 0, 0),
                Event::Pointer(1311, 0),
                Event::Button(Button::Primary, false, centre, 0),
            ],
        ),
        (
            // The second press of a double click fails: the first came up, Shift too.
            (
                "click",
                json!({"x": 500, "y": 500, "count": 2, "modifiers": ["shift"]}),
            ),
            (is_button_down, 2),
            vec![
                Event::Pointer(centre, centre),
                Event::Key(0xe1, true),
                Event::Button(Button::Primary, true, centre, centre),
                Event::Button(Button::Primary, false, centre, centre),
                Event::Key(0xe1, false),
            ],
        ),
    ];
    for ((tool, arguments), (matches, nth), expected) in cases {
        let harness = Harness::new(MAC);
        harness.show(0, picture(1, 1000, 1000, |_, _| [0, 0, 0, 255]));
        harness.fail(matches, nth);
        let results = harness.call(&[(tool, arguments)]);
        assert!(Harness::is_error(&results[0]), "{tool}: {}", results[0]);
        assert_eq!(harness.input_events(), expected, "{tool}");
    }
}

#[test]
fn a_picture_that_stopped_is_an_error_and_never_a_still_screen() {
    let harness = Harness::new(MAC);
    harness.show(0, shade(1, 100));
    harness.stop_picture("The decoder stopped.");
    let results = harness.call(&[
        ("screenshot", json!({})),
        (
            "wait_for_screen",
            json!({"until": "stable", "timeout_ms": 2000}),
        ),
    ]);
    for result in &results {
        assert!(Harness::is_error(result), "{result}");
        assert!(
            Harness::text(result).contains("The decoder stopped."),
            "{result}"
        );
    }
}

const KEY_A: u16 = 0x04;

/// The words an action that lost input begins with.
fn stopped_prefix() -> String {
    rdx_words::agent::input::stopped_during("")
        .trim_end()
        .to_owned()
}

/// An input action answers done only once the host renewed its lease after the input had a
/// round trip to arrive: a renewal that came while the input was still on its way says
/// nothing of it.
#[test]
fn input_is_done_only_after_a_renewal_later_than_its_round_trip() {
    let harness = Harness::new(MAC);
    // The key goes down at 0 and up a gap later; with the half round trip and margin on top
    // the settle ends past the renewal at 250 ms, which therefore does not count.
    harness.set_rtt(Some(std::time::Duration::from_millis(200)));
    let results = harness.call(&[("key", json!({"combo": "a"}))]);
    assert_eq!(
        Harness::text(&results[0]),
        r#"{"done":true}"#,
        "{}",
        results[0]
    );
    assert_eq!(harness.input_events(), key_events(&press(KEY_A)));
    let now = harness.now_ms();
    assert!((500..520).contains(&now), "done at {now} ms");
}

/// A driver that cannot tell the lease, as the headed one, answers as soon as the input is
/// out.
#[test]
fn input_through_a_driver_that_cannot_tell_its_lease_is_done_without_waiting() {
    let harness = Harness::new(MAC);
    harness.set_rtt(Some(std::time::Duration::from_millis(40)));
    harness.lease_unknown();
    let results = harness.call(&[("key", json!({"combo": "a"}))]);
    assert_eq!(
        Harness::text(&results[0]),
        r#"{"done":true}"#,
        "{}",
        results[0]
    );
    // Two packets, each followed by the 8 ms gap.
    assert_eq!(harness.now_ms(), 16);
}

/// A host that stops renewing during the action fails it, with what keeps input from the
/// host now, after the keys were let go: by the lease running out, with the session's own
/// note, or by the backstop when the viewer still takes it for held and has no note.
#[test]
fn input_whose_lease_stops_being_renewed_is_an_error_that_says_why() {
    use rdx_words::agent::input::HOST_NOT_TAKING;
    for (lapses, note) in [(true, FAKE_NOTE), (false, HOST_NOT_TAKING)] {
        let harness = Harness::new(MAC);
        harness.set_rtt(Some(std::time::Duration::from_millis(40)));
        harness.stop_renewing_at(0, lapses);
        let results = harness.call(&[("key", json!({"combo": "shift+a"}))]);
        let text = Harness::text(&results[0]);
        assert!(Harness::is_error(&results[0]), "lapses {lapses}: {text}");
        assert!(text.starts_with(&stopped_prefix()), "{text}");
        assert!(text.ends_with(note), "lapses {lapses}: {text}");
        assert_eq!(
            harness.input_events(),
            key_events(&[(0xe1, true), (KEY_A, true), (KEY_A, false), (0xe1, false)])
        );
        // The backstop: settle, a lease's lifetime and a round trip after the last packet.
        assert!(
            harness.now_ms() <= 32 + 80 + 1500 + 40 + 10,
            "{}",
            harness.now_ms()
        );
    }
}

/// A host that ended the lease and began another, during the action or after its last
/// packet, dropped what was held under the first: the action fails, and says that input
/// reaches the host again.
#[test]
fn input_under_a_lease_the_host_replaced_is_an_error() {
    use rdx_words::agent::input::TAKING_AGAIN;
    let cases = [
        (
            "type_text",
            json!({"text": "hello world", "method": "keys"}),
            100,
        ),
        ("key", json!({"combo": "a"}), 50),
        // A drag goes under the same watch, and its button still comes up.
        (
            "drag",
            json!({"points": [{"x": 0, "y": 0}, {"x": 500, "y": 0}], "duration_ms": 200}),
            100,
        ),
    ];
    for (tool, arguments, at_ms) in cases {
        let harness = Harness::new(MAC);
        harness.show(0, picture(1, 1000, 1000, |_, _| [0, 0, 0, 255]));
        harness.new_epoch_at(at_ms);
        let results = harness.call(&[(tool, arguments)]);
        let text = Harness::text(&results[0]);
        assert!(Harness::is_error(&results[0]), "{tool}: {text}");
        assert!(text.starts_with(&stopped_prefix()), "{text}");
        assert!(text.ends_with(TAKING_AGAIN), "{tool}: {text}");
        let events = harness.input_events();
        let downs = events.iter().filter(|e| matches!(e, Event::Key(_, true)));
        let ups = events.iter().filter(|e| matches!(e, Event::Key(_, false)));
        assert_eq!(downs.count(), ups.count(), "{tool}: every key let go");
        let pressed = events
            .iter()
            .filter(|e| matches!(e, Event::Button(_, true, ..)));
        let released = events
            .iter()
            .filter(|e| matches!(e, Event::Button(_, false, ..)));
        assert_eq!(
            pressed.count(),
            released.count(),
            "{tool}: every button let go"
        );
    }
}

/// `session_info` says what keeps input from the host while input does not reach it, and
/// nothing of it while it does.
#[test]
fn session_info_explains_input_only_while_it_does_not_reach_the_host() {
    let harness = Harness::new(MAC);
    harness.stop_renewing_at(0, true);
    let results = harness.call(&[
        ("session_info", json!({})),
        ("key", json!({"combo": "a"})),
        ("session_info", json!({})),
    ]);
    let info = |result: &Value| serde_json::from_str::<Value>(&Harness::text(result)).unwrap();
    assert!(
        info(&results[0]).get("input_note").is_none(),
        "{}",
        results[0]
    );
    let key = Harness::text(&results[1]);
    assert!(Harness::is_error(&results[1]), "{key}");
    assert!(key.starts_with(&stopped_prefix()), "{key}");
    let paused = info(&results[2]);
    assert_eq!(paused["input_state"], "paused");
    assert_eq!(paused["input_note"], FAKE_NOTE, "{paused}");
}

/// A refusal of input says how much of the action went out: nothing when the first packet
/// was refused, and that some of it may have reached the host once a packet was taken, also
/// when only the releases were refused. An agent told nothing was sent would do it all
/// again.
#[test]
fn a_refusal_of_input_says_whether_anything_of_the_action_went_out() {
    let nothing = rdx_words::agent::input::nothing_sent(FAKE_NOTE);
    let some = rdx_words::agent::input::stopped_during(FAKE_NOTE);
    let cases = [
        (
            "type_text",
            json!({"text": "hello world", "method": "keys"}),
            0,
            &nothing,
        ),
        (
            "type_text",
            json!({"text": "hello world", "method": "keys"}),
            3,
            &some,
        ),
        // Both keys went down; their releases are refused.
        ("key", json!({"combo": "shift+a"}), 2, &some),
        ("key", json!({"combo": "a"}), 0, &nothing),
    ];
    for (tool, arguments, taken, expected) in cases {
        let harness = Harness::new(MAC);
        harness.refuse_input_after(taken);
        let results = harness.call(&[(tool, arguments)]);
        let text = Harness::text(&results[0]);
        assert!(
            Harness::is_error(&results[0]),
            "{tool} after {taken}: {text}"
        );
        assert_eq!(&text, expected, "{tool} after {taken}");
        assert_eq!(harness.input_events().len(), taken, "{tool}");
    }
}

/// An action that began while no lease was held goes by the lease its first packet found
/// once it was taken: a grant that arrived meanwhile confirms it, and packets taken while
/// no lease was ever held reached no host.
#[test]
fn an_action_begun_without_a_lease_goes_by_the_one_its_first_packet_found() {
    let harness = Harness::new(MAC);
    harness.first_grant(FirstGrant::OnFirstInput);
    let results = harness.call(&[("key", json!({"combo": "a"}))]);
    assert_eq!(
        Harness::text(&results[0]),
        r#"{"done":true}"#,
        "{}",
        results[0]
    );

    let harness = Harness::new(MAC);
    harness.first_grant(FirstGrant::Never);
    let results = harness.call(&[("key", json!({"combo": "a"}))]);
    let text = Harness::text(&results[0]);
    assert!(Harness::is_error(&results[0]), "{text}");
    assert_eq!(text, rdx_words::agent::input::stopped_during(FAKE_NOTE));
    assert_eq!(harness.input_events(), key_events(&press(KEY_A)));
}

#[test]
fn action_screenshot_takes_frame_arriving_during_action_without_settling_stall() {
    let baseline = Harness::new(MAC);
    baseline.show(0, picture(1, 2560, 1600, |_, _| [10, 20, 30, 255]));
    baseline.show(10, picture(2, 2560, 1600, |_, _| [40, 50, 60, 255]));
    baseline.call(&[
        ("screenshot", json!({})),
        ("click", json!({"x": 640, "y": 400})),
    ]);

    let harness = Harness::new(MAC);
    harness.show(0, picture(1, 2560, 1600, |_, _| [10, 20, 30, 255]));
    harness.show(10, picture(2, 2560, 1600, |_, _| [40, 50, 60, 255]));
    let results = harness.call(&[
        ("screenshot", json!({})),
        ("click", json!({"x": 640, "y": 400, "screenshot": true})),
    ]);
    assert!(!Harness::is_error(&results[1]), "{}", results[1]);
    let texts: Vec<&str> = results[1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "text")
        .map(|item| item["text"].as_str().unwrap())
        .collect();
    let described: Value = serde_json::from_str(texts.last().unwrap()).unwrap();
    assert_eq!(described["frame_id"], 2);
    assert_eq!(harness.now_ms(), baseline.now_ms());
}
