//! `rdx-term tmux-rpc --protocol 2` as the phone drives it: frames in, frames out.
//!
//! The live tests start their own tmux server under a private `TMUX_TMPDIR`, so they never
//! reach the user's default server. They are ignored by default.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::{json, Value};

const BINARY: &str = env!("CARGO_BIN_EXE_rdx-term");
const FRAME_WAIT: Duration = Duration::from_secs(15);
static NEXT_DIRECTORY: AtomicUsize = AtomicUsize::new(0);

/// A directory of this test's own, removed when it ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let name = format!(
            "rdx-term-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// One running helper.
struct Helper {
    child: Child,
    stdin: ChildStdin,
    frames: Receiver<Value>,
}

impl Helper {
    fn start(configure: impl FnOnce(&mut Command)) -> Self {
        let mut command = Command::new(BINARY);
        command
            .args(["tmux-rpc", "--protocol", "2"])
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("RDX_TERM_TMUX")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        configure(&mut command);
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, frames) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines() {
                let Ok(line) = line else { break };
                let frame: Value = serde_json::from_str(&line).expect("every line is a JSON frame");
                assert_eq!(frame["protocol"], "stdio-tmux");
                assert_eq!(frame["version"], 2);
                if sender.send(frame).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            frames,
        }
    }

    fn send(&mut self, fields: Value) {
        let mut request = json!({"protocol": "stdio-tmux", "version": 2});
        for (key, value) in fields.as_object().unwrap() {
            request[key] = value.clone();
        }
        writeln!(self.stdin, "{request}").unwrap();
    }

    fn frame(&self) -> Value {
        self.frames
            .recv_timeout(FRAME_WAIT)
            .expect("the helper answers in time")
    }

    /// The next frame of `kind`, skipping unsolicited snapshots in between.
    fn frame_of(&self, kind: &str) -> Value {
        loop {
            let frame = self.frame();
            if frame["type"] == kind {
                return frame;
            }
            assert!(
                frame["type"] == "snapshot" && frame.get("request_id").is_none(),
                "unexpected {frame}"
            );
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const FAKE_TMUX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-tmux");
const STAND_IN_TMUX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/stand-in-tmux");

fn use_fake_tmux(version: &str) -> impl FnOnce(&mut Command) + '_ {
    move |command| {
        command.env("RDX_TERM_TMUX", FAKE_TMUX);
        command.env("RDX_TERM_FAKE_TMUX_VERSION", version);
    }
}

#[test]
fn a_tmux_below_the_floor_is_named_and_refused_at_attach() {
    let mut helper = Helper::start(use_fake_tmux("tmux 3.1c"));
    let ready = helper.frame();
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["tmux_version"], "tmux 3.1c");
    assert_eq!(ready["features"], json!([]));
    helper.send(json!({"type": "attach", "request_id": "attach-1"}));
    let refusal = helper.frame();
    assert_eq!(refusal["type"], "error");
    assert_eq!(refusal["request_id"], "attach-1");
    assert_eq!(refusal["code"], "tmux_version_unsupported");
    assert_eq!(refusal["fatal"], false);
}

#[test]
fn a_missing_tmux_is_reported_as_unavailable() {
    let scratch = Scratch::new();
    let mut helper = Helper::start(|command| {
        command.env("RDX_TERM_TMUX", scratch.0.join("absent"));
    });
    let ready = helper.frame();
    assert_eq!(ready["tmux_version"], "unavailable");
    assert_eq!(ready["features"], json!([]));
    helper.send(json!({"type": "attach", "request_id": "attach-1"}));
    assert_eq!(helper.frame()["code"], "tmux_not_found");
}

#[test]
fn requests_before_attach_and_repeated_ids_are_refused() {
    let mut helper = Helper::start(use_fake_tmux("tmux 3.6"));
    let ready = helper.frame();
    assert_eq!(
        ready["features"],
        json!([
            "workspaces",
            "tabs",
            "panes",
            "pane_resize",
            "window_resize",
            "pane_capture"
        ])
    );
    helper.send(json!({"type": "refresh", "request_id": "r-1", "server_epoch": "E".repeat(43)}));
    assert_eq!(helper.frame()["code"], "not_attached");
    helper.send(json!({"type": "refresh", "request_id": "r-1", "server_epoch": "E".repeat(43)}));
    let repeated = helper.frame();
    assert_eq!(
        (repeated["code"].as_str(), repeated["request_id"].as_str()),
        (Some("duplicate_request_id"), Some("r-1"))
    );
    writeln!(helper.stdin, "not json").unwrap();
    let invalid = helper.frame();
    assert_eq!(invalid["code"], "invalid_json");
    assert!(invalid.get("request_id").is_none());
}

#[test]
fn a_request_line_over_the_bound_ends_the_helper_with_a_fatal_error() {
    let mut helper = Helper::start(use_fake_tmux("tmux 3.6"));
    helper.frame();
    helper
        .stdin
        .write_all(&vec![b'x'; 1024 * 1024 + 1])
        .unwrap();
    let fatal = helper.frame();
    assert_eq!(
        (fatal["code"].as_str(), fatal["fatal"].as_bool()),
        (Some("request_too_large"), Some(true))
    );
    assert_eq!(helper.child.wait().unwrap().code(), Some(1));
}

#[test]
fn any_other_command_line_is_a_usage_error() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    for protocol in [OsStr::new("1"), OsStr::from_bytes(b"\xff")] {
        let status = Command::new(BINARY)
            .args([OsStr::new("tmux-rpc"), OsStr::new("--protocol"), protocol])
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(2), "{protocol:?}");
    }
}

/// This test binary, forced to run one live test with `path` as its whole `PATH`.
fn forced_live_test(path: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--ignored",
            "--exact",
            "with_no_default_server_attach_reports_no_workspaces",
            "--test-threads=1",
        ])
        .env("PATH", path);
    command
}

fn stdout_and_stderr(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn forced_live_tests_fail_against_a_tmux_below_the_floor() {
    let bin = Scratch::new();
    std::os::unix::fs::symlink(FAKE_TMUX, bin.0.join("tmux")).unwrap();
    let output = forced_live_test(&bin.0)
        .env("RDX_TERM_FAKE_TMUX_VERSION", "tmux 3.5a")
        .output()
        .unwrap();
    let text = stdout_and_stderr(&output);
    assert_eq!(output.status.code(), Some(101), "{text}");
    assert!(
        text.contains("need tmux 3.6 or newer") && text.contains("tmux 3.5a"),
        "{text}"
    );
    assert!(!text.contains("ignored, "), "{text}");
}

#[test]
fn forced_live_tests_fail_when_tmux_is_missing() {
    let empty = Scratch::new();
    let output = forced_live_test(&empty.0).output().unwrap();
    let text = stdout_and_stderr(&output);
    assert_eq!(output.status.code(), Some(101), "{text}");
    assert!(
        text.contains("forced live tmux tests need tmux 3.6 or newer; tmux was not found on PATH"),
        "{text}"
    );
    assert!(!text.contains("ignored, "), "{text}");
}

/// Why the `tmux` on `PATH` cannot run the live tests, if it cannot.
fn tmux_meets_the_floor() -> Result<(), String> {
    let output = match Command::new("tmux").arg("-V").output() {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err("tmux was not found on PATH".to_owned());
        }
        Err(error) => return Err(format!("`tmux -V` could not start: {error}")),
    };
    if !output.status.success() {
        return Err(format!("`tmux -V` exited with {}", output.status));
    }
    if rdx_term::version::check_version_output(&output.stdout).is_err() {
        let label = String::from_utf8_lossy(&output.stdout);
        return Err(format!("`tmux -V` printed {:?}", label.trim()));
    }
    Ok(())
}

/// A tmux server of the test's own, under a private `TMUX_TMPDIR`.
struct LiveServer {
    scratch: Scratch,
}

impl LiveServer {
    /// A private server when this tmux is 3.6 or newer.
    ///
    /// A missing tmux, a `tmux -V` that fails, or a tmux below the floor fails the
    /// test, so a forced run never passes or reports ignored on a machine that cannot
    /// run it.
    fn require() -> Self {
        if let Err(reason) = tmux_meets_the_floor() {
            panic!(
                "forced live tmux tests need tmux {} or newer; {reason}",
                rdx_term::version::MINIMUM_VERSION
            );
        }
        Self {
            scratch: Scratch::new(),
        }
    }

    fn tmux(&self, args: &[&str]) -> std::process::Output {
        Command::new("tmux")
            .args(["-f", "/dev/null"])
            .args(args)
            .env("TMUX_TMPDIR", &self.scratch.0)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .output()
            .unwrap()
    }

    fn start(&self) {
        self.start_with("exec sleep 600");
    }

    fn start_with(&self, command: &str) {
        let started = self.tmux(&[
            "new-session",
            "-d",
            "-s",
            "work",
            "-x",
            "80",
            "-y",
            "24",
            "--",
            "sh",
            "-c",
            command,
        ]);
        assert!(
            started.status.success(),
            "tmux server started: {}",
            tmux_detail(&started)
        );
    }

    fn socket_path(&self) -> String {
        let output = self.tmux(&["display-message", "-p", "#{socket_path}"]);
        assert!(
            output.status.success(),
            "socket path: {}",
            tmux_detail(&output)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// `kill-server` can return while the socket file is still there. The next server has to
    /// wait until that file is gone, or it starts on the same socket.
    fn wait_until_socket_gone(&self, path: &str) {
        let deadline = Instant::now() + FRAME_WAIT;
        let socket = Path::new(path);
        loop {
            if !socket.exists() {
                return;
            }
            // This tmux leaves a dead socket behind. Nothing is listening, so the file is
            // the old server and the next one needs the path clear.
            if UnixStream::connect(path).is_err() {
                match fs::remove_file(path) {
                    Ok(()) => return,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                    Err(_) => {}
                }
            }
            assert!(
                Instant::now() < deadline,
                "tmux socket still accepted connections after kill-server"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn helper(&self) -> Helper {
        let directory = self.scratch.0.clone();
        Helper::start(move |command| {
            command.env("TMUX_TMPDIR", directory);
        })
    }
}

impl Drop for LiveServer {
    fn drop(&mut self) {
        let _ = self.tmux(&["kill-server"]);
    }
}

fn tmux_detail(output: &std::process::Output) -> String {
    format!(
        "exit {:?} stderr {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn attach(helper: &mut Helper) -> Value {
    let ready = helper.frame();
    assert_eq!(ready["type"], "ready", "ready frame: {ready}");
    helper.send(
        json!({"type": "attach", "request_id": "attach-1", "accept_pane_reset_chunks": true}),
    );
    let snapshot = helper.frame();
    assert_eq!(
        (snapshot["type"].as_str(), snapshot["request_id"].as_str()),
        (Some("snapshot"), Some("attach-1")),
        "attach frame: {snapshot}"
    );
    snapshot
}

fn first_pane(snapshot: &Value) -> &Value {
    &snapshot["workspaces"][0]["tabs"][0]["panes"][0]
}

#[test]
#[ignore = "drives a real tmux server"]
fn with_no_default_server_attach_reports_no_workspaces() {
    let server = LiveServer::require();
    let mut helper = server.helper();
    let snapshot = attach(&mut helper);
    assert_eq!(snapshot["workspaces"], json!([]));
    assert_eq!(snapshot["server_epoch"].as_str().unwrap().len(), 43);
    assert!(
        !server.tmux(&["list-sessions"]).status.success(),
        "attach started no server"
    );
}

#[test]
#[ignore = "drives a real tmux server"]
fn attach_and_refresh_describe_the_default_server() {
    let server = LiveServer::require();
    server.start();
    let mut helper = server.helper();
    let snapshot = attach(&mut helper);
    let workspace = &snapshot["workspaces"][0];
    assert_eq!(workspace["title"], "work");
    assert_eq!(workspace["attached"], false);
    assert_eq!(
        workspace["tabs"][0]["linked_workspace_ids"],
        json!([workspace["id"]])
    );
    let pane = first_pane(&snapshot);
    assert_eq!(
        (pane["columns"].as_u64(), pane["rows"].as_u64()),
        (Some(80), Some(24))
    );
    assert_eq!(pane["bindings"], json!([]));
    let epoch = snapshot["server_epoch"].clone();

    helper.send(json!({"type": "refresh", "request_id": "refresh-1", "server_epoch": epoch}));
    let refreshed = helper.frame_of("snapshot");
    assert_eq!(refreshed["request_id"], "refresh-1");
    assert_eq!(refreshed["server_epoch"], epoch);
    assert!(refreshed["revision"].as_u64() > snapshot["revision"].as_u64());

    let restarted = attach(&mut server.helper());
    assert_eq!(
        restarted["server_epoch"], epoch,
        "a helper restart keeps the server's epoch"
    );
}

#[test]
#[ignore = "drives a real tmux server"]
fn a_capture_returns_the_panes_text() {
    let server = LiveServer::require();
    server.start_with("printf 'line-one\\nline-two\\n'; exec sleep 600");
    let mut helper = server.helper();
    let snapshot = attach(&mut helper);
    let (epoch, pane_id) = (
        snapshot["server_epoch"].clone(),
        first_pane(&snapshot)["id"].clone(),
    );
    let deadline = Instant::now() + FRAME_WAIT;
    for attempt in 0.. {
        let id = format!("capture-{attempt}");
        helper.send(json!({"type": "pane_capture", "request_id": id, "server_epoch": epoch, "pane_id": pane_id, "line_count": 10}));
        let result = helper.frame_of("result");
        assert_eq!(
            (result["request_id"].as_str(), result["action"].as_str()),
            (Some(id.as_str()), Some("pane_capture"))
        );
        let text = STANDARD
            .decode(result["captured_data"].as_str().unwrap())
            .unwrap();
        if text == b"line-one\nline-two" {
            assert_eq!(result["captured_line_count"], 2);
            assert_eq!(result["capture_truncated"], false);
            return;
        }
        assert!(Instant::now() < deadline, "the pane never showed its text");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "drives a real tmux server"]
fn resizes_answer_with_a_result_and_a_snapshot_of_the_new_grid() {
    let server = LiveServer::require();
    server.start();
    let split = server.tmux(&["split-window", "-h", "-t", "work"]);
    assert!(
        split.status.success(),
        "split-window: {}",
        tmux_detail(&split)
    );
    let mut helper = server.helper();
    let snapshot = attach(&mut helper);
    let epoch = snapshot["server_epoch"].clone();
    let pane = first_pane(&snapshot);
    let (pane_id, columns) = (pane["id"].clone(), pane["columns"].as_u64().unwrap());

    helper.send(json!({"type": "pane_resize", "request_id": "pane-resize-1", "server_epoch": epoch, "pane_id": pane_id, "direction": "right", "cells": 5}));
    let result = helper.frame_of("result");
    assert_eq!(
        (result["action"].as_str(), result["pane_id"].as_str()),
        (Some("pane_resize"), pane_id.as_str())
    );
    let resized = helper.frame_of("snapshot");
    assert_eq!(first_pane(&resized)["columns"].as_u64(), Some(columns + 5));

    helper.send(json!({"type": "window_resize", "request_id": "window-resize-1", "server_epoch": epoch, "pane_id": pane_id, "columns": 60, "rows": 20}));
    assert_eq!(helper.frame_of("result")["action"], "window_resize");
    let window = helper.frame_of("snapshot");
    assert_eq!(first_pane(&window)["rows"].as_u64(), Some(20));
}

#[test]
#[ignore = "drives a real tmux server"]
fn unported_requests_and_stale_epochs_are_refused() {
    let server = LiveServer::require();
    server.start();
    let mut helper = server.helper();
    let snapshot = attach(&mut helper);
    let (epoch, pane_id) = (
        snapshot["server_epoch"].clone(),
        first_pane(&snapshot)["id"].clone(),
    );
    helper.send(json!({"type": "pane_select", "request_id": "select-1", "server_epoch": epoch, "pane_id": pane_id}));
    let unported = helper.frame_of("error");
    assert_eq!(
        (unported["code"].as_str(), unported["request_id"].as_str()),
        (Some("unsupported_request"), Some("select-1"))
    );
    helper.send(
        json!({"type": "refresh", "request_id": "refresh-1", "server_epoch": "E".repeat(43)}),
    );
    assert_eq!(helper.frame_of("error")["code"], "server_epoch_mismatch");
}

#[test]
#[ignore = "drives a real tmux server"]
fn a_server_that_ends_is_announced_and_the_epoch_rotates() {
    let server = LiveServer::require();
    server.start();
    let mut helper = server.helper();
    let snapshot = attach(&mut helper);
    let epoch = snapshot["server_epoch"].clone();
    let killed = server.tmux(&["kill-server"]);
    assert!(
        killed.status.success(),
        "kill-server: {}",
        tmux_detail(&killed)
    );
    let ended = helper.frame();
    assert_eq!(
        (ended["type"].as_str(), &ended["server_epoch"]),
        (Some("server_ended"), &epoch)
    );
    let empty = helper.frame();
    assert_eq!(empty["type"], "snapshot");
    assert_eq!(empty["workspaces"], json!([]));
    assert_ne!(empty["server_epoch"], epoch);
}

#[test]
#[ignore = "drives a real tmux server"]
fn a_request_whose_server_was_replaced_is_refused_and_never_runs_on_the_new_one() {
    let server = LiveServer::require();
    server.start();
    let mut helper = server.helper();
    let snapshot = attach(&mut helper);
    let (epoch, pane_id) = (
        snapshot["server_epoch"].clone(),
        first_pane(&snapshot)["id"].clone(),
    );
    // A poll that reports the rename puts the next poll a whole interval away, so the
    // request below is what first sees the replaced server.
    let renamed = server.tmux(&["rename-session", "-t", "work", "renamed"]);
    assert!(
        renamed.status.success(),
        "rename-session: {}",
        tmux_detail(&renamed)
    );
    while helper.frame()["workspaces"][0]["title"] != "renamed" {}
    let socket = server.socket_path();
    let killed = server.tmux(&["kill-server"]);
    assert!(
        killed.status.success(),
        "kill-server: {}",
        tmux_detail(&killed)
    );
    server.wait_until_socket_gone(&socket);
    server.start();
    helper.send(json!({"type": "pane_capture", "request_id": "capture-1", "server_epoch": epoch, "pane_id": pane_id, "line_count": 10}));
    let ended = helper.frame();
    assert_eq!(
        (ended["type"].as_str(), &ended["server_epoch"]),
        (Some("server_ended"), &epoch)
    );
    let refusal = helper.frame_of("error");
    assert_eq!(
        (refusal["request_id"].as_str(), refusal["code"].as_str()),
        (Some("capture-1"), Some("server_changed"))
    );
}

struct StandIn {
    scratch: Scratch,
    _listener: UnixListener,
}

impl StandIn {
    fn new(mode: &str) -> Self {
        let scratch = Scratch::new();
        fs::write(scratch.0.join("mode"), mode).unwrap();
        let socket = scratch.0.join("default");
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        Self {
            scratch,
            _listener: listener,
        }
    }

    fn helper(&self) -> Helper {
        let root = self.scratch.0.clone();
        Helper::start(move |command| {
            command.env("RDX_TERM_TMUX", STAND_IN_TMUX);
            command.env("STANDIN_ROOT", root);
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.scratch.0.join(name)
    }

    fn log(&self) -> String {
        fs::read_to_string(self.path("log")).unwrap_or_default()
    }
}

fn capture(helper: &mut Helper, epoch: &Value, pane_id: &Value) {
    helper.send(json!({
        "type": "pane_capture",
        "request_id": "capture-1",
        "server_epoch": epoch,
        "pane_id": pane_id,
        "line_count": 10
    }));
}

#[test]
fn a_guarded_command_whose_server_nonce_does_not_match_is_refused_without_ending_the_server() {
    let standin = StandIn::new("mismatch");
    let mut helper = standin.helper();
    let snapshot = attach(&mut helper);
    let epoch = snapshot["server_epoch"].clone();
    capture(&mut helper, &epoch, &first_pane(&snapshot)["id"]);
    let refusal = helper.frame();
    assert_eq!(
        (
            refusal["type"].as_str(),
            refusal["code"].as_str(),
            refusal["request_id"].as_str(),
            refusal["server_epoch"].as_str(),
        ),
        (
            Some("error"),
            Some("server_changed"),
            Some("capture-1"),
            epoch.as_str(),
        ),
        "{}",
        standin.log()
    );
}

#[test]
fn a_failed_guarded_command_rechecks_and_reports_a_server_that_has_gone() {
    let standin = StandIn::new("fail-then-absent");
    let mut helper = standin.helper();
    let snapshot = attach(&mut helper);
    let epoch = snapshot["server_epoch"].clone();
    capture(&mut helper, &epoch, &first_pane(&snapshot)["id"]);
    let ended = helper.frame();
    assert_eq!(
        (ended["type"].as_str(), &ended["server_epoch"]),
        (Some("server_ended"), &epoch),
        "{}",
        standin.log()
    );
    let refusal = helper.frame();
    assert_eq!(
        (refusal["code"].as_str(), refusal["request_id"].as_str()),
        (Some("server_changed"), Some("capture-1")),
        "{}",
        standin.log()
    );
}

#[test]
fn steady_state_refresh_does_not_reinstall_server_options() {
    let standin = StandIn::new("steady");
    let mut helper = standin.helper();
    let snapshot = attach(&mut helper);
    let epoch = snapshot["server_epoch"].clone();
    helper.send(json!({"type": "refresh", "request_id": "refresh-1", "server_epoch": epoch}));
    let refreshed = helper.frame_of("snapshot");
    assert_eq!(refreshed["request_id"], "refresh-1");
    assert_eq!(refreshed["server_epoch"], epoch);
    let log = standin.log();
    let set_option_calls = log
        .lines()
        .filter(|line| line.contains("set-option"))
        .count();
    assert_eq!(set_option_calls, 1, "{log}");
}

#[test]
fn server_replacement_rotates_epoch_and_announces_server_ended() {
    let standin = StandIn::new("replace");
    let mut helper = standin.helper();
    let snapshot = attach(&mut helper);
    let epoch = snapshot["server_epoch"].clone();
    fs::write(standin.path("pid"), "5252").unwrap();
    fs::write(standin.path("lifetime"), "C".repeat(43)).unwrap();
    fs::write(standin.path("nonce"), "D".repeat(43)).unwrap();
    helper.send(json!({"type": "refresh", "request_id": "refresh-1", "server_epoch": epoch}));
    let ended = helper.frame();
    assert_eq!(
        (ended["type"].as_str(), &ended["server_epoch"]),
        (Some("server_ended"), &epoch),
        "{}",
        standin.log()
    );
    let refusal = helper.frame_of("error");
    assert_eq!(
        refusal["request_id"].as_str(),
        Some("refresh-1"),
        "{}",
        standin.log()
    );
    assert!(
        matches!(
            refusal["code"].as_str(),
            Some("server_changed" | "server_epoch_mismatch")
        ),
        "{refusal}\n{}",
        standin.log()
    );
    assert_ne!(refusal["server_epoch"], epoch);
}

fn flood_until_refused(mode_width: usize, count: usize) {
    let standin = StandIn::new("block");
    let mut helper = standin.helper();
    assert_eq!(helper.frame()["type"], "ready");
    helper.send(
        json!({"type": "attach", "request_id": "attach-1", "accept_pane_reset_chunks": true}),
    );
    let deadline = Instant::now() + FRAME_WAIT;
    while !standin.path("blocked").exists() {
        assert!(
            Instant::now() < deadline,
            "list-panes never blocked\n{}",
            standin.log()
        );
        thread::sleep(Duration::from_millis(10));
    }
    let line = vec![b'x'; mode_width];
    for _ in 0..count {
        helper.stdin.write_all(&line).unwrap();
        helper.stdin.write_all(b"\n").unwrap();
    }
    helper.stdin.flush().unwrap();
    fs::write(standin.path("release"), b"").unwrap();
    let fatal = loop {
        let frame = helper.frame();
        if frame["code"] == "too_many_requests" {
            break frame;
        }
    };
    assert_eq!(fatal["fatal"], true, "{}", standin.log());
    assert_eq!(helper.child.wait().unwrap().code(), Some(1));
}

#[test]
fn a_request_queue_past_its_byte_limit_ends_the_helper() {
    flood_until_refused(1024 * 1024, 9);
}

#[test]
fn a_request_queue_past_its_count_ends_the_helper() {
    flood_until_refused(1, 257);
}

fn read_frame_line(stream: &mut UnixStream) -> String {
    let mut line = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        let read = stream.read(&mut byte).expect("a frame line");
        assert_ne!(read, 0, "helper closed stdout");
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
    }
    String::from_utf8(line).unwrap()
}

#[test]
fn a_shared_socket_keeps_answering_when_a_response_write_stalls() {
    let (mut peer, helper_end) = UnixStream::pair().unwrap();
    let send_buffer: libc::c_int = 1024;
    let narrowed = unsafe {
        libc::setsockopt(
            helper_end.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            &send_buffer as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    assert_eq!(narrowed, 0, "{}", std::io::Error::last_os_error());
    let helper_stdout = helper_end.try_clone().unwrap();
    let mut child = Command::new(BINARY)
        .args(["tmux-rpc", "--protocol", "2"])
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("RDX_TERM_TMUX")
        .stdin(Stdio::from(OwnedFd::from(helper_end)))
        .stdout(Stdio::from(OwnedFd::from(helper_stdout)))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut peer_write = peer.try_clone().unwrap();
    let ready = read_frame_line(&mut peer);
    assert!(ready.contains("\"type\":\"ready\""), "{ready}");
    for _ in 0..20 {
        peer_write.write_all(b"not json\n").unwrap();
    }
    // Reading here unblocks the stalled write, so the shared-fd failure never happens.
    thread::sleep(Duration::from_millis(200));
    peer_write.write_all(b"not json\n").unwrap();
    thread::sleep(Duration::from_millis(200));

    let (sender, frames_in) = mpsc::channel();
    thread::spawn(move || {
        let mut peer_read = BufReader::new(peer);
        let mut line = String::new();
        loop {
            line.clear();
            match peer_read.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if sender.send(line.trim_end().to_owned()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let mut frames = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match frames_in.recv_timeout(Duration::from_millis(200)) {
            Ok(line) => frames.push(serde_json::from_str::<Value>(&line).unwrap()),
            Err(mpsc::RecvTimeoutError::Timeout) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                break
            }
        }
    }
    let status = child.try_wait().unwrap();
    if let Some(status) = status {
        let mut err = String::new();
        stderr.read_to_string(&mut err).unwrap();
        panic!("helper exited {status}: {err}\n{frames:?}");
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        frames.iter().any(|frame| frame["code"] == "invalid_json"),
        "{frames:?}"
    );
    assert!(
        frames.iter().all(|frame| frame["code"] != "input_failed"),
        "{frames:?}"
    );
}
