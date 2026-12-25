//! The headed driver against a viewer owner on a real socket, reached the way `rdx mcp
//! --headed` reaches the app's: the owner here greets one terminal and answers its agent
//! requests as the app's owner words them, and keeps what it was asked. What the app does with
//! a request is the app's own tests' (`rdx-app`, `owner/tests.rs`).
//!
//! Not checked here: that an idle agent keeps its window past the owner's 15 s lease. The
//! keep-alive runs on this process's clock, which nothing here may stand in for.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rdx_agent::{ConnectRequest, Driver, DriverErrorKind, StillTarget, Unnamed};
use rdx_control::client_owner::wire::{
    read_terminal_command, write_terminal_event, AgentHostPlatform, AgentInfo, AgentInput,
    AgentInputState, AgentMatrix, AgentRefusal, AgentReply, AgentRequest, AgentScreenshot,
    AgentSessionState, AgentStats, AgentWindow, TerminalCommand, TerminalEvent, MAX_AGENT_CHUNK,
};
use rdx_control::client_owner::OwnerInstance;
use rdx_devices::discovery::Unread;
use rdx_words::agent::headed as words;
use serde_json::{json, Value};

use super::super::serve::named;
use super::super::serve::tests::{
    crossed_cases, crossed_tailnet, lan_address, tailnet_v4, tailnet_v6, tailnet_with, unsaved,
    MINI,
};
use super::{window_for, HeadedDriver, HeadedHosts, OpenOwner};
use crate::devices::HostById;
use crate::owner_client::{Connection, OwnerSocket};

fn opener(socket: &OwnerSocket) -> OpenOwner {
    let path = socket.path.clone();
    Arc::new(move || Connection::running(&path, &mut || Ok(())))
}

/// The owner on `socket`: it greets the one terminal that connects, answers each of its
/// agent requests with `answer`, and hands back what it was asked once the terminal closed.
fn app_owner(
    socket: OwnerSocket,
    answer: fn(&AgentRequest) -> AgentReply,
) -> JoinHandle<Vec<AgentRequest>> {
    app_owner_sending(socket, replying(answer))
}

/// As [`app_owner`], for a server that connects: its directory asks on a terminal of its own
/// which window's host the agent named, and its driver then attaches on another.
fn app_owner_for_connect(
    socket: OwnerSocket,
    answer: impl FnMut(&AgentRequest) -> Vec<TerminalEvent> + Send + 'static,
) -> JoinHandle<Vec<AgentRequest>> {
    app_owner_serving(socket, 2, answer)
}

/// Each request answered with the one reply `answer` gives.
fn replying(
    answer: fn(&AgentRequest) -> AgentReply,
) -> impl FnMut(&AgentRequest) -> Vec<TerminalEvent> + Send + 'static {
    move |request| {
        vec![TerminalEvent::Agent {
            reply: answer(request),
        }]
    }
}

/// As [`app_owner`], answering each request with the frames `answer` gives, in order. A
/// terminal that closes while they are written ends the answer there.
fn app_owner_sending(
    socket: OwnerSocket,
    answer: impl FnMut(&AgentRequest) -> Vec<TerminalEvent> + Send + 'static,
) -> JoinHandle<Vec<AgentRequest>> {
    app_owner_serving(socket, 1, answer)
}

/// As [`app_owner_sending`], for `terminals` terminals that connect one after another: what
/// all of them asked, once the last one closed.
fn app_owner_serving(
    socket: OwnerSocket,
    terminals: usize,
    mut answer: impl FnMut(&AgentRequest) -> Vec<TerminalEvent> + Send + 'static,
) -> JoinHandle<Vec<AgentRequest>> {
    thread::spawn(move || {
        let mut heard = Vec::new();
        for _ in 0..terminals {
            let stream = socket.greet(OwnerInstance::from_bytes([9; 32]));
            serve_terminal(stream, &mut answer, &mut heard);
        }
        heard
    })
}

/// Answers the agent requests of one terminal with `answer` until it closes, keeping each in
/// `heard`.
fn serve_terminal(
    mut stream: std::os::unix::net::UnixStream,
    answer: &mut impl FnMut(&AgentRequest) -> Vec<TerminalEvent>,
    heard: &mut Vec<AgentRequest>,
) {
    loop {
        match read_terminal_command(&mut stream) {
            Ok(TerminalCommand::Agent { request }) => {
                let events = answer(&request);
                heard.push(request);
                for event in events {
                    if write_terminal_event(&mut stream, &event).is_err() {
                        break;
                    }
                }
            }
            Ok(_) => panic!("the terminal sent something other than an agent request"),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                ) =>
            {
                return
            }
            Err(error) => panic!("the terminal's frame could not be read: {error}"),
        }
    }
}

/// What the owner was asked, once its terminal closed within `within`.
fn closed_within(owner: JoinHandle<Vec<AgentRequest>>, within: Duration) -> Vec<AgentRequest> {
    let deadline = Instant::now() + within;
    while !owner.is_finished() {
        assert!(Instant::now() < deadline, "the terminal was left open");
        thread::sleep(Duration::from_millis(10));
    }
    owner.join().expect("the owner's thread failed")
}

/// What an agent does, without how often the driver asked how the window is.
fn acts(heard: Vec<AgentRequest>) -> Vec<AgentRequest> {
    heard
        .into_iter()
        .filter(|request| *request != AgentRequest::Info {})
        .collect()
}

fn window(window: u64, target: &str) -> AgentWindow {
    AgentWindow {
        window,
        target: Some(target.to_owned()),
        state: AgentSessionState::Presenting,
        has_agent: false,
    }
}

/// Two windows, the second showing `studio`, whose owner has taken over from its agent.
fn studio_taken_over(request: &AgentRequest) -> AgentReply {
    match request {
        AgentRequest::Windows {} => AgentReply::Windows {
            windows: vec![window(3, "node-laptop"), window(7, STUDIO)],
        },
        AgentRequest::Attach { window } => AgentReply::Attached { window: *window },
        AgentRequest::Info {} => AgentReply::Info {
            info: AgentInfo {
                window: 7,
                state: AgentSessionState::Presenting,
                input: Some(AgentInputState::Controlling),
                paused_by_owner: true,
                stats: AgentStats {
                    encoded_width: Some(1280),
                    encoded_height: Some(800),
                    ..AgentStats::default()
                },
                host_platform: None,
                features: Vec::new(),
            },
        },
        AgentRequest::Input { .. } => AgentReply::Refused {
            reason: AgentRefusal::PausedByOwner,
        },
        AgentRequest::Detach {} => AgentReply::Done {},
        other => panic!("the owner was not to be asked {other:?}"),
    }
}

/// A window of another host only: anything but the list is a mistake.
fn other_only(request: &AgentRequest) -> AgentReply {
    match request {
        AgentRequest::Windows {} => AgentReply::Windows {
            windows: vec![window(3, "node-laptop")],
        },
        other => panic!("the owner was not to be asked {other:?}"),
    }
}

/// The settings folder `rdx mcp` keeps its allowlist and log in.
struct Settings(PathBuf);

impl Settings {
    /// A folder with no allowlist.
    fn without_allowlist() -> Self {
        let name = format!("rdx-headed-{}", &rdx_control::nonce().unwrap()[..16]);
        let dir = std::env::temp_dir().join(name);
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    /// A folder whose allowlist lists `host` alone.
    fn allowing(host: &str) -> Self {
        Self::allowing_all(&[host.to_owned()])
    }

    /// A folder whose allowlist lists `hosts`.
    fn allowing_all(hosts: &[String]) -> Self {
        let settings = Self::without_allowlist();
        let allowlist = json!({ "hosts": hosts }).to_string();
        fs::write(settings.0.join("agent-mcp.json"), allowlist).unwrap();
        settings
    }

    fn allowlist(&self) -> String {
        self.0.join("agent-mcp.json").display().to_string()
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn call(id: u64, tool: &str, arguments: Value) -> String {
    let params = json!({ "name": tool, "arguments": arguments });
    let message = json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params });
    format!("{message}\n")
}

/// This computer's Tailscale status, as `rdx mcp --headed` reads it.
type Status = Box<dyn Fn() -> Result<Vec<u8>, Unread> + Send>;

fn status_of(bytes: Vec<u8>) -> Status {
    Box::new(move || Ok(bytes.clone()))
}

/// The node id of the machine `studio` of [`studio_tailnet`]: what a window the app joined
/// by that name was joined at.
const STUDIO: &str = "node-studio";

/// The crossed tailnet of `serve`'s tests with the machine `studio` in it.
fn studio_tailnet() -> Vec<u8> {
    tailnet_with(json!({"ID": STUDIO, "UserID": 7, "HostName": "studio",
        "DNSName": "studio.example.ts.net.", "TailscaleIPs": [tailnet_v4(9)]}))
}

/// What `rdx mcp --headed` answers `lines` over [`studio_tailnet`], then ends as their end
/// ends it.
fn served(lines: &[String], open: &OpenOwner, settings: &Settings) -> Vec<Value> {
    served_over(lines, open, settings, status_of(studio_tailnet()))
}

/// As [`served`], where this computer's Tailscale status is `status` and no LAN pairing is
/// saved.
fn served_over(
    lines: &[String],
    open: &OpenOwner,
    settings: &Settings,
    status: Status,
) -> Vec<Value> {
    served_with(lines, open, settings, Box::new(unsaved), status)
}

/// The saved LAN pairing a typed host names, as `rdx mcp --headed` looks it up.
type Saved = Box<dyn Fn(&str) -> HostById + Send>;

/// As [`served_over`], where `saved` gives the saved LAN pairings.
fn served_with(
    lines: &[String],
    open: &OpenOwner,
    settings: &Settings,
    saved: Saved,
    status: Status,
) -> Vec<Value> {
    let input = lines.concat();
    let mut output = Vec::new();
    let driver = Box::new(HeadedDriver::new(Arc::clone(open)));
    let hosts = Box::new(HeadedHosts::new(Arc::clone(open), saved, status));
    rdx_agent::serve(
        input.as_bytes(),
        &mut output,
        driver,
        hosts,
        settings.0.clone(),
        Box::new(|| Ok(())),
    )
    .unwrap();
    let output = String::from_utf8(output).unwrap();
    output
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["result"].clone())
        .collect()
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap()
}

fn connect_to(host: &str) -> ConnectRequest {
    ConnectRequest {
        host: host.to_owned(),
        display: None,
        app: None,
        width: 1280,
        height: 800,
    }
}

/// The allowlist is read before anything reaches the app: while there is none, no terminal
/// connects to ask which window's host the agent named.
#[test]
fn connect_without_an_allowlist_is_refused_before_the_app_is_asked() {
    let settings = Settings::without_allowlist();
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    let answers = served(
        &[call(1, "connect", json!({"host": "studio"}))],
        &open,
        &settings,
    );
    assert_eq!(answers[0]["isError"], true);
    assert!(
        text(&answers[0]).starts_with("No host is allowed"),
        "{answers:?}"
    );
    assert!(!socket.was_reached(), "the app's owner was asked");
}

/// A window's host the allowlist does not allow is refused once the app said which windows it
/// has, and no window is attached.
#[test]
fn a_host_the_owner_did_not_list_is_refused_without_an_attach() {
    let settings = Settings::allowing("studio");
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    let owner = app_owner(socket, other_only);
    let answers = served(
        &[call(1, "connect", json!({"host": "laptop"}))],
        &open,
        &settings,
    );
    assert_eq!(answers[0]["isError"], true);
    assert!(
        text(&answers[0]).starts_with("laptop is not allowed"),
        "{answers:?}"
    );
    let heard = owner.join().expect("the terminal never closed");
    assert_eq!(heard, [AgentRequest::Windows {}]);
}

/// The app's windows show a host's desktop and are never seated for one application's window:
/// `connect` with `app` and `list_apps` are refused in one sentence that sends the agent to
/// `rdx mcp` without `--headed`. The app is asked only for its window list, which admits the
/// window's host, and no window is attached; the driver refuses it on its own, before the app
/// is asked anything.
#[test]
fn one_apps_window_is_refused_in_headed_mode_without_attaching_a_window() {
    let settings = Settings::allowing("studio");
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    let owner = app_owner_serving(socket, 2, replying(macos_studio));
    let answers = served(
        &[
            call(
                1,
                "connect",
                json!({"host": "studio", "app": "com.apple.dt.Devices"}),
            ),
            call(2, "list_apps", json!({"host": "studio"})),
        ],
        &open,
        &settings,
    );
    for refused in &answers {
        assert_eq!(refused["isError"], true, "{answers:?}");
        assert_eq!(text(refused), words::NO_APP_WINDOW);
    }
    let heard = owner.join().expect("the terminal never closed");
    assert_eq!(heard, [AgentRequest::Windows {}, AgentRequest::Windows {}]);

    let socket = OwnerSocket::bind();
    let mut driver = HeadedDriver::new(opener(&socket));
    let request = ConnectRequest {
        app: Some("com.apple.dt.Devices".into()),
        ..connect_to("studio")
    };
    let refused = driver.connect(request).unwrap_err();
    assert_eq!(refused.kind, DriverErrorKind::Unavailable);
    assert_eq!(refused.message, words::NO_APP_WINDOW);
    assert!(!socket.was_reached(), "the app's owner was asked");
}

/// The app's windows take no stills: `native_screenshot` is refused in one sentence that
/// sends the agent to `rdx mcp` without `--headed`, before the app is asked anything.
#[test]
fn a_native_screenshot_is_refused_in_headed_mode_without_asking_the_app() {
    let settings = Settings::allowing("studio");
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    let answers = served(&[call(1, "native_screenshot", json!({}))], &open, &settings);
    assert_eq!(answers[0]["isError"], true, "{answers:?}");
    assert_eq!(text(&answers[0]), words::NO_NATIVE_SCREENSHOT);
    let mut driver = HeadedDriver::new(open);
    let refused = driver.stills(StillTarget::AllDisplays).unwrap_err();
    assert_eq!(refused.kind, DriverErrorKind::Unavailable);
    assert_eq!(refused.message, words::NO_NATIVE_SCREENSHOT);
    assert!(!socket.was_reached(), "the app's owner was asked");
}

/// `connect` attaches the window that shows the host, whatever case the agent wrote it in;
/// a refusal of the owner's own taking over reaches the agent as such; and the end of the
/// agent's input detaches the window and closes the terminal.
#[test]
fn an_agent_drives_the_window_of_its_host_and_lets_go_of_it_when_its_input_ends() {
    let settings = Settings::allowing("studio");
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    let owner = app_owner_for_connect(socket, replying(studio_taken_over));
    let lines = [
        call(1, "connect", json!({"host": "Studio"})),
        call(2, "key", json!({"combo": "a"})),
    ];
    let answers = served(&lines, &open, &settings);
    assert_eq!(answers[0]["isError"], false, "{answers:?}");
    let connected: Value = serde_json::from_str(text(&answers[0])).unwrap();
    assert_eq!(
        (&connected["picture_width"], &connected["picture_height"]),
        (&json!(1280), &json!(800))
    );
    assert_eq!(answers[1]["isError"], true);
    assert_eq!(text(&answers[1]), words::PAUSED_BY_OWNER);
    let heard = owner.join().expect("the terminal never closed");
    // What the agent did; the driver also asks how the window is, whenever it needs to.
    let acts = acts(heard);
    let key_a = AgentInput::Key {
        usage: 4,
        down: true,
    };
    assert_eq!(
        acts,
        [
            AgentRequest::Windows {},
            AgentRequest::Windows {},
            AgentRequest::Attach { window: 7 },
            AgentRequest::Input { input: key_a },
            AgentRequest::Detach {},
        ]
    );
}

/// The driver attaches only a window joined at exactly the target admission handed it,
/// without RDX's default port, so a window joined at a target of another case, opened
/// meanwhile, is never attached.
#[test]
fn a_window_is_attached_only_at_its_exact_target() {
    let studio = vec![window(3, "studio"), window(4, "studio:49379")];
    let crossed = vec![window(3, "studio"), window(4, "Studio")];
    assert_eq!(window_for(&crossed, "Studio").map(|w| w.window), Some(4));
    assert_eq!(window_for(&studio, "Studio").map(|w| w.window), None);
    assert_eq!(
        window_for(&studio, "studio:49379").map(|w| w.window),
        Some(3)
    );
}

/// A host no window shows is refused in the shared words, and no window is attached.
#[test]
fn a_host_no_window_shows_is_refused_without_an_attach() {
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    let owner = app_owner(socket, other_only);
    let mut driver = HeadedDriver::new(open);
    let refused = driver.connect(connect_to("studio")).unwrap_err();
    assert_eq!(refused.message, words::no_window_for("studio"));
    assert_eq!(refused.kind, DriverErrorKind::Invalid);
    drop(driver);
    let heard = owner.join().expect("the terminal never closed");
    assert_eq!(heard, [AgentRequest::Windows {}]);
}

/// Where no owner serves the socket, the agent is told the app is not running.
#[test]
fn an_app_that_is_not_running_is_told_as_such() {
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    drop(socket);
    let mut driver = HeadedDriver::new(open);
    let refused = driver.connect(connect_to("studio")).unwrap_err();
    assert_eq!(refused.message, words::APP_NOT_RUNNING);
    assert_eq!(refused.kind, DriverErrorKind::Unavailable);
}

/// The window `7` showing `studio`, presenting, on a macOS host that settled input and the
/// clipboard; whatever the agent does is carried out.
fn macos_studio(request: &AgentRequest) -> AgentReply {
    match request {
        AgentRequest::Windows {} => AgentReply::Windows {
            windows: vec![window(7, STUDIO)],
        },
        AgentRequest::Attach { window } => AgentReply::Attached { window: *window },
        AgentRequest::Info {} => AgentReply::Info {
            info: AgentInfo {
                window: 7,
                state: AgentSessionState::Presenting,
                input: Some(AgentInputState::Controlling),
                paused_by_owner: false,
                stats: AgentStats {
                    encoded_width: Some(SHOT_WIDTH),
                    encoded_height: Some(SHOT_HEIGHT),
                    ..AgentStats::default()
                },
                host_platform: Some(AgentHostPlatform::Macos),
                features: vec!["input".into(), "clipboard".into()],
            },
        },
        AgentRequest::Input { .. }
        | AgentRequest::ClipboardWrite { .. }
        | AgentRequest::Detach {} => AgentReply::Done {},
        other => panic!("the owner was not to be asked {other:?}"),
    }
}

const SHOT_WIDTH: u32 = 128;
const SHOT_HEIGHT: u32 = 96;

/// A screenshot of `SHOT_WIDTH` by `SHOT_HEIGHT`, numbered `frame_id` by the window's
/// presenter, in full range BT.601: white above row 64 and red from there, whose chroma only
/// the second of its two chunks carries.
fn screenshot_frames(frame_id: u64) -> Vec<TerminalEvent> {
    let header =
        AgentScreenshot::new(frame_id, SHOT_WIDTH, SHOT_HEIGHT, AgentMatrix::Bt601, true).unwrap();
    let (width, height) = (SHOT_WIDTH as usize, SHOT_HEIGHT as usize);
    let mut planes = vec![255; width * height];
    planes[width * 64..].fill(76);
    for row in 0..height / 2 {
        let pair = if row < 32 { [128, 128] } else { [85, 255] };
        for _ in 0..width / 2 {
            planes.extend_from_slice(&pair);
        }
    }
    assert_eq!((planes.len(), header.chunks), (header.planes_len(), 2));
    assert!(width * height + 32 * width > MAX_AGENT_CHUNK);
    shot_frames(header, &planes)
}

/// The header of a screenshot and the chunks of its `planes`, as the owner sends them.
fn shot_frames(header: AgentScreenshot, planes: &[u8]) -> Vec<TerminalEvent> {
    let mut frames = vec![TerminalEvent::Agent {
        reply: AgentReply::Screenshot { screenshot: header },
    }];
    for (index, bytes) in planes.chunks(MAX_AGENT_CHUNK).enumerate() {
        frames.push(TerminalEvent::AgentChunk {
            index: index as u32,
            bytes: bytes.to_vec(),
        });
    }
    frames
}

fn pixel(frame: &rdx_agent::Frame, x: u32, y: u32) -> [u8; 4] {
    let at = ((y * frame.width + x) * 4) as usize;
    frame.rgba[at..at + 4].try_into().unwrap()
}

/// What `macos_studio` answers, with `shot` giving the frames of each screenshot.
fn studio_with_shots(
    mut shot: impl FnMut() -> Vec<TerminalEvent> + Send + 'static,
) -> impl FnMut(&AgentRequest) -> Vec<TerminalEvent> + Send + 'static {
    move |request| match request {
        AgentRequest::Screenshot {} => shot(),
        other => vec![TerminalEvent::Agent {
            reply: macos_studio(other),
        }],
    }
}

/// A screenshot of the window is its header's picture, put together from its chunks in order
/// and read with its matrix and range. A wait for a newer picture asks again while the window
/// hands back the one it gave last, as a still screen does, and takes the next one.
#[test]
fn a_screenshot_is_put_together_from_its_chunks_and_a_wait_asks_again_for_a_newer_one() {
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    let mut ids = [10, 10, 11].into_iter();
    let owner = app_owner_sending(
        socket,
        studio_with_shots(move || screenshot_frames(ids.next().unwrap())),
    );
    let mut driver = HeadedDriver::new(open);
    driver.connect(connect_to(STUDIO)).unwrap();
    let first = driver.frame().unwrap().expect("no picture");
    assert_eq!((first.width, first.height), (SHOT_WIDTH, SHOT_HEIGHT));
    assert_eq!(first.rgba.len(), (SHOT_WIDTH * SHOT_HEIGHT * 4) as usize);
    assert_eq!(pixel(&first, 0, 0), [255, 255, 255, 255]);
    assert_eq!(pixel(&first, 127, 63), [255, 255, 255, 255]);
    for (x, y) in [(0, 64), (127, 95)] {
        let [red, green, blue, alpha] = pixel(&first, x, y);
        assert!(
            red > 240 && green < 16 && blue < 16 && alpha == 255,
            "{x},{y}"
        );
    }
    let next = driver
        .wait_frame(first.id, Duration::from_secs(10))
        .unwrap();
    let next = next.expect("no newer picture");
    assert!(next.id > first.id, "{} after {}", next.id, first.id);
    drop(driver);
    let heard = acts(closed_within(owner, Duration::from_secs(10)));
    let asked = heard
        .iter()
        .filter(|request| **request == AgentRequest::Screenshot {});
    assert_eq!(asked.count(), 3);
}

/// A window's frame ids start over with each presenter it makes, so any other id is a new
/// picture: a lower one on the same connection, and on a connection after the first even the
/// id the window gave last. The agent's ids only grow, across connections too.
#[test]
fn a_picture_after_the_windows_ids_start_over_is_newer_on_any_connection() {
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    let mut ids = [10, 1, 1].into_iter();
    let owner = app_owner_serving(
        socket,
        2,
        studio_with_shots(move || screenshot_frames(ids.next().unwrap_or(1))),
    );
    let mut driver = HeadedDriver::new(open);
    driver.connect(connect_to(STUDIO)).unwrap();
    let first = driver.frame().unwrap().expect("no picture");
    let lower = driver
        .wait_frame(first.id, Duration::from_secs(10))
        .unwrap();
    let lower = lower.expect("a lower id was not a newer picture");
    assert!(lower.id > first.id, "{} after {}", lower.id, first.id);
    driver.connect(connect_to(STUDIO)).unwrap();
    let again = driver
        .wait_frame(lower.id, Duration::from_secs(10))
        .unwrap();
    let again = again.expect("the last id on a new connection was not a newer picture");
    assert!(again.id > lower.id, "{} after {}", again.id, lower.id);
    drop(driver);
    let heard = acts(closed_within(owner, Duration::from_secs(10)));
    let asked = heard
        .iter()
        .filter(|request| **request == AgentRequest::Screenshot {});
    assert_eq!(asked.count(), 3);
}

/// A picture of a 2560 by 1440 screen, some 340 chunks, is put together as fast as the owner
/// writes it: on the hardware run each one took about 5 s, a rest of 10 ms or more after every
/// chunk. The bound is below what those rests alone add up to, and far above a debug build's
/// time for the whole picture, its colours included.
#[test]
fn a_full_size_screenshot_is_put_together_promptly() {
    let (width, height) = (2560, 1440);
    let header = AgentScreenshot::new(4, width, height, AgentMatrix::Bt709, false).unwrap();
    let planes: Vec<u8> = (0..header.planes_len())
        .map(|at| (at % 251) as u8)
        .collect();
    assert!(header.chunks > 300, "{} chunks", header.chunks);
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    let shot = move || shot_frames(header, &planes);
    let owner = app_owner_sending(socket, studio_with_shots(shot));
    let mut driver = HeadedDriver::new(open);
    driver.connect(connect_to(STUDIO)).unwrap();
    let started = Instant::now();
    let frame = driver.frame().unwrap().expect("no picture");
    let took = started.elapsed();
    assert_eq!((frame.width, frame.height), (width, height));
    assert!(
        took < Duration::from_secs(2),
        "a full-size screenshot took {took:?}"
    );
    drop(driver);
    closed_within(owner, Duration::from_secs(10));
}

/// The window's round trip in whole milliseconds, to the nearest: one under a millisecond, as
/// a wired path through Tailscale has, is 1 and never 0, which the hardware run reported.
#[test]
fn a_round_trip_under_a_millisecond_is_not_reported_as_none() {
    for (rtt_us, rtt_ms) in [(400, 1), (1_600, 2), (4_260, 4)] {
        let socket = OwnerSocket::bind();
        let open = opener(&socket);
        let owner = app_owner_sending(socket, move |request| {
            let reply = match macos_studio_or_displays(request) {
                AgentReply::Info { mut info } => {
                    info.stats.rtt_us = Some(rtt_us);
                    AgentReply::Info { info }
                }
                other => other,
            };
            vec![TerminalEvent::Agent { reply }]
        });
        let mut driver = HeadedDriver::new(open);
        driver.connect(connect_to(STUDIO)).unwrap();
        assert_eq!(driver.info().rtt_ms, Some(rtt_ms), "{rtt_us} us");
        drop(driver);
        closed_within(owner, Duration::from_secs(10));
    }
}

/// `session_info` says what keeps the agent's input from the host whenever the window's input
/// is not controlling: a paused one as the headless mode says it, and a window that does not
/// hold input in headed mode's own words.
#[test]
fn the_window_info_explains_input_that_does_not_reach_the_host() {
    let cases = [
        (AgentInputState::Controlling, None),
        (
            AgentInputState::Paused,
            Some(rdx_words::agent::input::HOST_NOT_TAKING),
        ),
        (AgentInputState::Released, Some(words::NO_INPUT)),
        (
            AgentInputState::ViewOnly,
            Some(rdx_words::agent::input::VIEW_ONLY),
        ),
    ];
    for (input, expected) in cases {
        let socket = OwnerSocket::bind();
        let open = opener(&socket);
        let owner = app_owner_sending(socket, move |request| {
            let reply = match macos_studio_or_displays(request) {
                AgentReply::Info { mut info } => {
                    info.input = Some(input);
                    AgentReply::Info { info }
                }
                other => other,
            };
            vec![TerminalEvent::Agent { reply }]
        });
        let mut driver = HeadedDriver::new(open);
        driver.connect(connect_to(STUDIO)).unwrap();
        assert_eq!(driver.info().input_note.as_deref(), expected, "{input:?}");
        drop(driver);
        closed_within(owner, Duration::from_secs(10));
    }
}

/// What `macos_studio` answers, and a host that offers no choice of displays.
fn macos_studio_or_displays(request: &AgentRequest) -> AgentReply {
    match request {
        AgentRequest::Displays {} => AgentReply::Refused {
            reason: AgentRefusal::HostUnsupported,
        },
        other => macos_studio(other),
    }
}

/// A screenshot whose chunks do not follow its header as it said is refused, and the
/// connection that carried it is closed, since nothing on it can be paired with a request
/// any more: a chunk out of order, one that runs past the planes, too few bytes in all, and
/// another answer in their midst.
#[test]
fn a_screenshot_whose_chunks_do_not_follow_its_header_closes_the_connection() {
    /// The header and first chunk of a whole screenshot, then what `case` sends after them.
    fn broken(case: usize) -> Vec<TerminalEvent> {
        let chunk = |index: u32, bytes: Vec<u8>| TerminalEvent::AgentChunk { index, bytes };
        let mut frames = screenshot_frames(10);
        frames.truncate(2);
        let after = match case {
            0 => {
                frames.truncate(1);
                chunk(1, vec![0; 16])
            }
            1 => chunk(1, vec![0; MAX_AGENT_CHUNK]),
            2 => chunk(1, vec![0; 16]),
            _ => TerminalEvent::Agent {
                reply: AgentReply::Done {},
            },
        };
        frames.push(after);
        frames
    }
    let cases = [
        "out of order",
        "past the planes",
        "too short",
        "another answer",
    ];
    for (case, name) in cases.into_iter().enumerate() {
        let socket = OwnerSocket::bind();
        let open = opener(&socket);
        let owner = app_owner_sending(socket, studio_with_shots(move || broken(case)));
        let mut driver = HeadedDriver::new(open);
        driver.connect(connect_to(STUDIO)).unwrap();
        let refused = driver.frame().unwrap_err();
        assert_eq!(refused.message, words::SCREENSHOT_BROKEN, "{name}");
        assert_eq!(refused.kind, DriverErrorKind::Failed);
        // Closed by the refusal, while the driver still stands.
        let heard = closed_within(owner, Duration::from_secs(10));
        assert_eq!(heard.last(), Some(&AgentRequest::Screenshot {}));
        let after = driver.frame().unwrap_err();
        assert_eq!(after.kind, DriverErrorKind::NotConnected);
    }
}

/// `connect` says the host's platform and features as the window's session reports them,
/// and on a macOS host a paste is Command+V, pressed and let go of after the text reached
/// the host's clipboard.
#[test]
fn a_paste_on_a_macos_host_is_command_v() {
    let settings = Settings::allowing("studio");
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    let owner = app_owner_for_connect(socket, replying(macos_studio));
    let lines = [
        call(1, "connect", json!({"host": "studio"})),
        call(2, "type_text", json!({"text": "hi", "method": "paste"})),
    ];
    let answers = served(&lines, &open, &settings);
    assert_eq!(answers[0]["isError"], false, "{answers:?}");
    let connected: Value = serde_json::from_str(text(&answers[0])).unwrap();
    assert_eq!(connected["host_platform"], "macos");
    assert_eq!(connected["features"], json!(["input", "clipboard"]));
    assert_eq!(answers[1]["isError"], false, "{answers:?}");
    let key = |usage, down| AgentRequest::Input {
        input: AgentInput::Key { usage, down },
    };
    let (command, v) = (0xe3, 0x19);
    assert_eq!(
        acts(owner.join().expect("the terminal never closed")),
        [
            AgentRequest::Windows {},
            AgentRequest::Windows {},
            AgentRequest::Attach { window: 7 },
            AgentRequest::ClipboardWrite { text: "hi".into() },
            key(command, true),
            key(v, true),
            key(v, false),
            key(command, false),
            AgentRequest::Detach {},
        ]
    );
}

/// A pointer action reads its point in the window's picture, which it asks for when the agent
/// has taken no screenshot yet: the middle of the picture reaches the window as the middle of
/// the wire's range.
#[test]
fn a_click_reads_its_point_in_the_windows_picture() {
    let settings = Settings::allowing("studio");
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    let owner = app_owner_for_connect(socket, studio_with_shots(|| screenshot_frames(10)));
    let middle = json!({"x": SHOT_WIDTH / 2, "y": SHOT_HEIGHT / 2});
    let lines = [
        call(1, "connect", json!({"host": "studio"})),
        call(2, "click", middle),
    ];
    let answers = served(&lines, &open, &settings);
    assert_eq!(answers[1]["isError"], false, "{answers:?}");
    let heard = acts(owner.join().expect("the terminal never closed"));
    let pressed = heard.iter().find_map(|request| match request {
        AgentRequest::Input {
            input: AgentInput::Button {
                down: true, x, y, ..
            },
        } => Some((*x, *y)),
        _ => None,
    });
    let (x, y) = pressed.expect("no button went down");
    for at in [x, y] {
        assert!((32_000..=33_600).contains(&at), "{x},{y}");
    }
}

/// The app's windows over [`crossed_tailnet`] and the LAN, each with the device it shows: X
/// and the laptop joined by name (so at their node ids), the laptop again and the mini at a
/// Tailscale address, this computer by its node, which the list does not show, and a LAN host
/// at its route.
fn crossed_windows() -> Vec<(AgentWindow, Option<String>)> {
    let port = rdx_control::PUBLIC_PORT;
    let lan = lan_address();
    let shows = |device: &str| Some(device.to_owned());
    vec![
        (window(2, "node-x"), shows("node-x")),
        (window(3, "node-laptop"), shows("node-laptop")),
        (
            window(4, &format!("[{}]:{port}", tailnet_v6(4))),
            shows("node-mini"),
        ),
        (
            window(5, &format!("{}:{port}", tailnet_v4(3))),
            shows("node-laptop"),
        ),
        (window(6, "node-here"), None),
        (window(8, &format!("{lan}:{port}")), shows(&lan)),
    ]
}

/// How one headed `connect` ended: the window the driver attached, or None where admission
/// refused it, in words that name the allowlist, with no window attached. Anything else (an
/// error from elsewhere, an attach beside an error, an app asked otherwise than the outcome
/// it expected) is the error.
type Connected = Result<Option<u64>, String>;

/// One `connect` to `typed` in headed mode, with `allowed` as the allowlist, while the app
/// shows `windows` and this computer's Tailscale status is `status`. The app serves the two
/// terminals of an admitted `connect` where `is_admitted` and the one of a refused one
/// otherwise; a `connect` that asks for another number ends in an error.
fn connect_headed(
    allowed: &[String],
    typed: &str,
    windows: &[AgentWindow],
    status: Status,
    is_admitted: bool,
) -> Connected {
    let saved: Saved = Box::new(unsaved);
    connect_headed_saved(allowed, typed, windows, saved, status, is_admitted)
}

/// As [`connect_headed`], where `saved` gives the saved LAN pairings.
fn connect_headed_saved(
    allowed: &[String],
    typed: &str,
    windows: &[AgentWindow],
    saved: Saved,
    status: Status,
    is_admitted: bool,
) -> Connected {
    let settings = Settings::allowing_all(allowed);
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    let shown = windows.to_vec();
    let terminals = if is_admitted { 2 } else { 1 };
    let owner = app_owner_serving(socket, terminals, move |request| {
        let reply = match request {
            AgentRequest::Windows {} => AgentReply::Windows {
                windows: shown.clone(),
            },
            other => macos_studio(other),
        };
        vec![TerminalEvent::Agent { reply }]
    });
    let lines = [call(1, "connect", json!({ "host": typed }))];
    let answers = served_with(&lines, &open, &settings, saved, status);
    let answer = &answers[0];
    let heard = owner
        .join()
        .map_err(|_| format!("the app was not asked as expected: {answer}"))?;
    let attached: Vec<u64> = heard
        .iter()
        .filter_map(|request| match request {
            AgentRequest::Attach { window } => Some(*window),
            _ => None,
        })
        .collect();
    match (answer["isError"] == true, attached.as_slice()) {
        (false, [window]) => Ok(Some(*window)),
        (true, []) if text(answer).contains(&settings.allowlist()) => Ok(None),
        _ => Err(format!("{answer} after {heard:?}")),
    }
}

/// Headed `connect` admits exactly what the default mode admits for the same allowlist and
/// text (`serve`'s `crossed_cases`, which that mode's own test holds it to), by the device the
/// text names and not by the text a window was joined at, and attaches a window that shows
/// that device. A window joined by name is at its machine's node id, so an allowlist naming
/// the machine's Tailscale address admits it when the agent types its name (#590).
#[test]
fn connect_admits_what_the_default_mode_admits_and_attaches_a_window_of_that_device() {
    let shown = crossed_windows();
    let windows: Vec<AgentWindow> = shown.iter().map(|(window, _)| window.clone()).collect();
    let mut wrong = Vec::new();
    for case in crossed_cases() {
        let device = case.joins.as_ref().map(|(_, device)| device);
        let status = status_of(crossed_tailnet());
        let outcome = connect_headed(
            &case.allowed,
            &case.typed,
            &windows,
            status,
            device.is_some(),
        );
        let is_right = match (device, &outcome) {
            (Some(device), Ok(Some(attached))) => shown.iter().any(|(window, shows)| {
                window.window == *attached && shows.as_ref() == Some(device)
            }),
            (None, Ok(None)) => true,
            _ => false,
        };
        if !is_right {
            wrong.push(format!("{:?} {:?}: {outcome:?}", case.allowed, case.typed));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A device the allowlist allows is refused while no window shows it, and nothing is
/// attached: the mini by its name with only X's window open, and a LAN address no window is
/// at. Of two windows that show one device, one no other agent drives is attached.
#[test]
fn a_device_is_attached_only_in_a_window_that_shows_it_and_first_in_one_no_agent_drives() {
    let lan = lan_address();
    let only_x = [window(2, "node-x")];
    for typed in [MINI, lan.as_str()] {
        let allowed = [typed.to_owned()];
        let status = status_of(crossed_tailnet());
        let outcome = connect_headed(&allowed, typed, &only_x, status, false);
        assert_eq!(outcome, Ok(None), "{typed}");
    }
    let laptop = tailnet_v4(3).to_string();
    let driven = AgentWindow {
        has_agent: true,
        ..window(3, "node-laptop")
    };
    let free = window(5, &format!("{laptop}:{}", rdx_control::PUBLIC_PORT));
    let status = status_of(crossed_tailnet());
    let outcome = connect_headed(&[laptop], "laptop", &[driven, free], status, true);
    assert_eq!(outcome, Ok(Some(5)));
}

/// The saved pairing `pairing` at `address`, named by its whole id or by its LAN row's id
/// `row_id`; no other text names a saved pairing.
fn saved_pairing(pairing: &'static str, row_id: String, address: String) -> Saved {
    Box::new(move |typed: &str| {
        if typed == pairing || typed == row_id {
            HostById::Address {
                address: address.clone(),
                id: pairing.to_owned(),
                handle: [7; 16],
            }
        } else {
            HostById::NotSaved
        }
    })
}

/// A saved pairing named by its id is refused with nothing attached, also where the allowlist
/// names that id: a window at the pairing's address does not say which pairing it was joined
/// by, so the computer it shows may be another one that answers there now, which the default
/// mode, joining by that pairing alone, would refuse. The address, named in the allowlist and
/// typed, still attaches the window there.
#[test]
fn a_saved_pairings_id_is_refused_since_no_window_says_it_shows_that_pairings_host() {
    const PAIRING: &str = "0123456789ab";
    let lan = lan_address();
    let row_id = format!("lan:{}", "07".repeat(16));
    let at_lan = [window(8, &format!("{lan}:{}", rdx_control::PUBLIC_PORT))];
    let saved = || saved_pairing(PAIRING, row_id.clone(), lan.clone());
    let status = || status_of(crossed_tailnet());
    for typed in [PAIRING, row_id.as_str()] {
        let allowed = [typed.to_owned()];
        let outcome = connect_headed_saved(&allowed, typed, &at_lan, saved(), status(), false);
        assert_eq!(outcome, Ok(None), "{typed}");
    }
    let allowed = [lan.clone()];
    let outcome = connect_headed_saved(&allowed, &lan, &at_lan, saved(), status(), true);
    assert_eq!(outcome, Ok(Some(8)));
}

/// A LAN host typed with a port other than RDX's is the host at that socket address alone: a
/// window there shows it, one at the same address on RDX's port does not; and a host typed by
/// its address alone is shown only at RDX's port. `list_hosts` lists a window at another port
/// by its socket address, which the allowlist then allows as `connect` admits it.
#[test]
fn a_lan_window_shows_only_the_host_at_its_address_and_port() {
    let lan = lan_address();
    let other_port = format!("{lan}:5000");
    let at_rdx = window(8, &format!("{lan}:{}", rdx_control::PUBLIC_PORT));
    let at_other = window(9, &other_port);
    let status = || status_of(crossed_tailnet());
    let by_port = [other_port.clone()];
    let only_rdx = [at_rdx.clone()];
    let both = [at_rdx, at_other.clone()];
    let only_other = [at_other];
    let outcome = connect_headed(&by_port, &other_port, &only_rdx, status(), false);
    assert_eq!(outcome, Ok(None), "at RDX's port");
    let outcome = connect_headed(&by_port, &other_port, &both, status(), true);
    assert_eq!(outcome, Ok(Some(9)), "at both");
    let outcome = connect_headed(
        std::slice::from_ref(&lan),
        &lan,
        &only_other,
        status(),
        false,
    );
    assert_eq!(outcome, Ok(None), "the address alone at another port");
    let rows = listed(&by_port, &only_other, status());
    assert_eq!(
        (&rows[0]["join_target"], &rows[0]["allowed"]),
        (&json!(other_port), &json!(true)),
        "{rows:?}"
    );
}

/// `list_hosts` lists each window by the row of the device it shows, and marks it `allowed`
/// exactly where `connect` by its join target admits it and attaches a window of that same
/// device. A window of a machine the list does not show (this computer, by its node or its
/// address, or a tagged machine) has no join target and is never allowed, whatever the
/// allowlist names; nor is any Tailscale window while this computer's Tailscale status
/// cannot be read, while a LAN window is listed by its address all the same.
#[test]
fn list_hosts_shows_each_windows_device_and_allows_what_connect_admits() {
    let tagged = json!({"ID": "node-tagged", "UserID": 7, "HostName": "tagged",
        "Tags": ["tag:server"], "DNSName": "tagged.example.ts.net.",
        "TailscaleIPs": [tailnet_v4(5)]});
    let status = tailnet_with(tagged);
    let here_at = format!("{}:{}", tailnet_v4(1), rdx_control::PUBLIC_PORT);
    let mut windows: Vec<AgentWindow> = crossed_windows()
        .into_iter()
        .map(|(window, _)| window)
        .collect();
    windows.extend([window(7, "node-tagged"), window(9, &here_at)]);
    let lan = lan_address();
    let here_address = tailnet_v4(1).to_string();
    let tagged_address = tailnet_v4(5).to_string();
    let entries = [
        "X",
        "x",
        MINI,
        &lan,
        "here",
        "tagged",
        "node-here",
        "node-tagged",
        &here_at,
        &here_address,
        &tagged_address,
    ];
    let allowed: Vec<String> = entries.iter().map(|entry| (*entry).to_owned()).collect();
    let rows = listed(&allowed, &windows, status_of(status.clone()));
    let row_of = |window: u64| {
        rows.iter()
            .find(|row| row["window"] == window)
            .unwrap_or_else(|| panic!("window {window} is not listed: {rows:?}"))
    };
    let identity = |row: &Value| {
        let field = |name: &str| row[name].as_str().map(str::to_owned);
        (field("name"), field("join_target"), field("id"))
    };
    let some = |text: &str| Some(text.to_owned());
    let tailscale = |name: &str, last: u8, node: &str| {
        let id = format!("tailscale:{node}");
        (some(name), some(&tailnet_v4(last).to_string()), Some(id))
    };
    let expected = [
        (2, tailscale("X", 2, "node-x")),
        (3, tailscale("x", 3, "node-laptop")),
        (4, tailscale(MINI, 4, "node-mini")),
        (5, tailscale("x", 3, "node-laptop")),
        (6, (some("node-here"), None, None)),
        (7, (some("node-tagged"), None, None)),
        (8, (some(&lan), some(&lan), None)),
        (9, (some(&here_at), None, None)),
    ];
    let mut wrong = Vec::new();
    for (window, listed_as) in &expected {
        let row = row_of(*window);
        if identity(row) != *listed_as {
            wrong.push(format!("window {window} listed as {row}"));
        }
        let is_allowed = row["allowed"] == true;
        if is_allowed != listed_as.1.is_some() {
            wrong.push(format!("window {window} marked allowed: {is_allowed}"));
        }
        let typed = listed_as.1.as_ref().or(listed_as.0.as_ref()).unwrap();
        let status = status_of(status.clone());
        let outcome = connect_headed(&allowed, typed, &windows, status, is_allowed);
        let is_right = match &outcome {
            Ok(Some(attached)) => is_allowed && identity(row_of(*attached)) == identity(row),
            Ok(None) => !is_allowed,
            Err(_) => false,
        };
        if !is_right {
            wrong.push(format!("window {window}: connect to {typed}: {outcome:?}"));
        }
    }
    let unread: Status = Box::new(|| Err(Unread::Failed("Tailscale status is unavailable.")));
    for row in listed(&allowed, &windows, unread) {
        let is_lan = row["window"] == 8;
        let is_right = row["allowed"] == is_lan
            && row["join_target"].is_string() == is_lan
            && row["name"].as_str().is_some_and(|name| !name.is_empty());
        if !is_right {
            wrong.push(format!("with Tailscale unread: {row}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The rows `list_hosts` gives in headed mode, with `allowed` as the allowlist, while the app
/// shows `windows` and this computer's Tailscale status is `status`.
fn listed(allowed: &[String], windows: &[AgentWindow], status: Status) -> Vec<Value> {
    let listing = listing(allowed, windows, status);
    listing["devices"].as_array().unwrap().clone()
}

/// `list_hosts` marks a window's row `ambiguous_name` exactly when `connect` refuses its name
/// as naming more than one host, as the default mode's list does: here the window of the
/// machine whose host name `x` is another machine's MagicDNS name in another case. Where
/// this computer's Tailscale status cannot be read nothing is marked, and there is no warning.
#[test]
fn list_hosts_marks_the_windows_whose_names_connect_refuses_as_naming_more_than_one_host() {
    let windows: Vec<AgentWindow> = crossed_windows()
        .into_iter()
        .map(|(window, _)| window)
        .collect();
    let status = crossed_tailnet();
    let shown = listing(&[], &windows, status_of(status.clone()));
    let mut marked = Vec::new();
    for row in shown["devices"].as_array().unwrap() {
        let name = row["name"].as_str().unwrap();
        let is_refused = named(name, unsaved, || Ok(status.clone())) == Err(Unnamed::Ambiguous);
        let is_marked = row.get("ambiguous_name") == Some(&json!(true));
        assert_eq!(is_marked, is_refused, "{name}");
        assert!(is_marked || row.get("ambiguous_name").is_none(), "{name}");
        if is_marked {
            marked.push(row);
        }
    }
    assert_eq!(marked.len(), 2, "windows 3 and 5 both show the machine x");
    // Two windows of one machine are two marked rows and one warning.
    let target = tailnet_v4(3).to_string();
    let warning = format!(
        "x names more than one host, so connect refuses it: connect to this one by its \
         join_target, {target}."
    );
    assert_eq!(shown["warnings"], json!([warning]));

    let unread: Status = Box::new(|| Err(Unread::Failed("Tailscale status is unavailable.")));
    let shown = listing(&[], &windows, unread);
    let rows = shown["devices"].as_array().unwrap();
    assert!(rows.iter().all(|row| row.get("ambiguous_name").is_none()));
    assert!(shown.get("warnings").is_none(), "{shown}");
}

/// The whole result of `list_hosts` in headed mode, as [`listed`] gives its rows.
fn listing(allowed: &[String], windows: &[AgentWindow], status: Status) -> Value {
    let settings = Settings::allowing_all(allowed);
    let socket = OwnerSocket::bind();
    let open = opener(&socket);
    let shown = windows.to_vec();
    let owner = app_owner_serving(socket, 1, move |request| {
        let reply = match request {
            AgentRequest::Windows {} => AgentReply::Windows {
                windows: shown.clone(),
            },
            other => panic!("the owner was not to be asked {other:?}"),
        };
        vec![TerminalEvent::Agent { reply }]
    });
    let lines = [call(1, "list_hosts", json!({}))];
    let answers = served_over(&lines, &open, &settings, status);
    owner.join().expect("the terminal never closed");
    serde_json::from_str(text(&answers[0])).unwrap()
}
