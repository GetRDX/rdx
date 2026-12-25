use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct StateDir(PathBuf);

impl StateDir {
    fn new() -> Self {
        let root = std::env::temp_dir();
        loop {
            let path = root.join(format!(
                "rdx-cli-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("could not create test state: {error}"),
            }
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rdx"));
        command.env("RDX_STATE_DIR", &self.0);
        command
    }
}

impl Drop for StateDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("could not remove owned test state");
    }
}

#[test]
fn invalid_and_planned_commands_have_distinct_exit_codes_and_do_not_write_state() {
    let state = StateDir::new();
    for (args, code, message) in [
        (vec!["--json"], 2, "Invalid arguments."),
        (vec!["doctor", "extra"], 2, "Invalid arguments."),
        (
            vec!["host", "up", "--install", "--unattended"],
            1,
            "not_implemented:",
        ),
        (vec!["join", "--listen", "extra"], 2, "Invalid arguments."),
        (vec!["devices", "extra"], 2, "Invalid arguments."),
        (vec!["devices", "forget"], 2, "Invalid device id."),
        (vec!["pairings", "forget", "xyz"], 2, "Invalid device id."),
        (vec!["devices", "name"], 2, "Invalid device id or name."),
        (
            vec!["devices", "forget-key"],
            2,
            "Name one Tailscale device",
        ),
        (
            vec!["devices", "forget-key", "studio", "laptop"],
            2,
            "Name one Tailscale device",
        ),
        (
            vec!["devices", "name", "a1b2"],
            2,
            "Invalid device id or name.",
        ),
        (
            vec!["pairings", "name", "a1b2", "--clear", "extra"],
            2,
            "Invalid name.",
        ),
        (
            vec!["devices", "share-name", "yes"],
            2,
            "Run rdx devices share-name to see the setting",
        ),
        (
            vec!["host", "up", "--lan", "--no-lan"],
            2,
            "Use either --lan or --no-lan",
        ),
        (vec!["host", "down", "--no-lan"], 2, "Invalid arguments."),
        (
            vec!["host", "status", "one", "two"],
            2,
            "Invalid arguments.",
        ),
        // Nothing on a host lets in a Tailscale device without its grant, so no word saves
        // such a setting, and the lines for every device are not printed beside a named one.
        (
            vec!["host", "access", "all"],
            2,
            "Run rdx host access to see who may connect over Tailscale",
        ),
        (
            vec!["host", "access", "snippet", "--all", "Studio"],
            2,
            "Run rdx host access to see who may connect over Tailscale",
        ),
        (
            vec!["host", "lan", "maybe"],
            2,
            "Run rdx host lan to see LAN hosting, rdx host lan on or rdx host lan off, or rdx host lan reset-attempts.",
        ),
        // The words of the removed LAN access command are no command.
        (
            vec!["host", "lan", "access", "all", "--yes"],
            2,
            "Run rdx host lan to see LAN hosting, rdx host lan on or rdx host lan off, or rdx host lan reset-attempts.",
        ),
        // The media route setting is switched by its full words only.
        (
            vec!["host", "media", "on"],
            2,
            "or rdx host media inside-tailscale on or rdx host media inside-tailscale off.",
        ),
        (
            vec![
                "host",
                "up",
                "--media-inside-tailscale",
                "--no-media-inside-tailscale",
            ],
            2,
            "Use either --media-inside-tailscale or --no-media-inside-tailscale once.",
        ),
        (
            vec!["host", "down", "--no-media-inside-tailscale"],
            2,
            "apply to rdx host up.",
        ),
        // The sound setting is switched by on and off only, on every platform: the usage
        // is answered before a platform that has no such setting is looked at.
        (
            vec!["host", "audio", "maybe"],
            2,
            "or rdx host audio on or rdx host audio off.",
        ),
        (
            vec!["host", "up", "--audio", "--no-audio"],
            2,
            "Use either --audio or --no-audio once.",
        ),
        (
            vec!["host", "down", "--no-audio"],
            2,
            "apply to rdx host up.",
        ),
        // An update takes `--check` alone, so a mistyped flag never installs anything.
        (
            vec!["update", "--force"],
            2,
            "or rdx update --check to only see whether there is one.",
        ),
        (
            vec!["update", "--check", "--check"],
            2,
            "or rdx update --check to only see whether there is one.",
        ),
    ] {
        let output = state.command().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(code));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8(output.stderr).unwrap().contains(message));
    }
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

#[test]
fn invalid_history_fails_without_replacing_saved_data_or_emitting_partial_json() {
    let state = StateDir::new();
    let history = state.0.join("devices.json");
    let bytes = b"{invalid history";
    fs::write(&history, bytes).unwrap();
    for args in [vec!["--list"], vec!["--list", "--json"]] {
        let output = state.command().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "Device history is invalid.\n"
        );
        assert_eq!(fs::read(&history).unwrap(), bytes);
        assert_eq!(fs::read_dir(&state.0).unwrap().count(), 1);
    }
}

#[test]
fn doctor_reports_uninspected_capabilities_without_creating_state() {
    let state = StateDir::new();
    let output = state.command().args(["doctor", "--json"]).output().unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema_version"], 1);
    // Every platform reads the installed components. A build whose compiled catalog does not
    // pin one (Windows without its catalog, Linux without the development catalog, and a
    // development build compiled without the app's pin) has nothing to read for it, and says
    // so.
    // Whether the build may have been compiled without a component's pin: the Linux host's
    // development catalog, and the app's pin on macOS and Linux.
    for (name, has_catalog, may_be_unpinned) in [
        (
            "host",
            cfg!(any(
                target_os = "macos",
                all(target_os = "windows", feature = "windows-host-catalog")
            )),
            cfg!(all(target_os = "linux", feature = "development-catalog")),
        ),
        (
            "app",
            // Multi-package workspace test runs that include `rdx-app` unify `rdx-ops/in-app`
            // (which implies `rdx-ops/windows-app-catalog`), so `rdx doctor` inspects the
            // enclosing Windows app tree even when `rdx` itself omits `windows-app-catalog`.
            cfg!(all(target_os = "windows", feature = "windows-app-catalog"))
                || (cfg!(target_os = "windows") && rdx_ops::app_tree::BUNDLED),
            cfg!(any(target_os = "macos", target_os = "linux")),
        ),
    ] {
        // A release CLI that offers no app does not report one.
        let Some(state) = report["components"][name]["state"].as_str() else {
            assert_eq!(name, "app");
            assert_eq!(report["capabilities"][name], "not_implemented");
            continue;
        };
        if may_be_unpinned {
            assert_eq!(
                state == "no_catalog",
                report["capabilities"][name] == "not_implemented",
                "{name}: {state}"
            );
            if state == "no_catalog" {
                continue;
            }
        } else if !has_catalog {
            assert_eq!(state, "no_catalog");
            assert_eq!(report["capabilities"][name], "not_implemented");
            continue;
        }
        assert!(["matches", "not_installed", "not_verified"].contains(&state));
        let matches = state == "matches";
        assert_eq!(
            report["capabilities"][name],
            if matches { "available" } else { "unavailable" }
        );
        assert_eq!(report["components"][name]["version"].is_string(), matches);
    }
    // The libraries the Linux app needs are said only by a build that pins the app.
    let pins_app = cfg!(all(target_os = "linux", feature = "linux-app-catalog"));
    assert_eq!(report.get("app_runtime").is_some(), pins_app);
    // Linux also says whether this is the GNOME X11 session a background host captures. A
    // test run has none or not the account's, and either way the report says which.
    if cfg!(target_os = "linux") {
        let session = report["graphical_session"]["state"].as_str().unwrap();
        assert!(["gnome_x11", "unavailable"].contains(&session), "{session}");
    } else {
        assert!(report.get("graphical_session").is_none());
    }
    let tailscale = report["tailscale"].as_str().unwrap();
    assert!([
        "running",
        "not_running",
        "not_installed",
        "refused",
        "unknown"
    ]
    .contains(&tailscale));
    // Why RDX asks no Tailscale program is said exactly where it asks none.
    let asks_none = ["not_installed", "refused"].contains(&tailscale);
    assert_eq!(report["tailscale_note"].is_string(), asks_none);
    assert_eq!(report["permissions"]["state"], "host_only");
    assert_eq!(report["capabilities"]["authenticated_readiness"], "unknown");
    assert_eq!(
        report["capabilities"]["permission_checks"],
        "not_implemented"
    );
    let text = state.command().arg("doctor").output().unwrap();
    assert!(text.status.success());
    assert!(text.stderr.is_empty());
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("Permissions: "));
    assert!(text.contains("Tailscale: "));
    assert!(text.contains("\nHost: "));
    assert_eq!(
        text.contains("\nApp: "),
        !report["components"]["app"].is_null()
    );
    assert!(text.contains("\nLocal network: "));
    assert_eq!(
        text.contains("\nGraphical session: "),
        cfg!(target_os = "linux")
    );
    if cfg!(target_os = "macos") {
        assert!(text.contains("verified by the host itself"));
    }
    assert!(text
        .contains("Remote readiness has not been checked. Use --list for authenticated status."));
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// macOS has no way to ask whether an app may use the local network, and a search of the
/// network is what makes it show its question. Doctor therefore reports what `rdx tui` kept
/// of the viewer's last search, and searches nothing.
#[cfg(target_os = "macos")]
#[test]
fn doctor_says_what_was_last_seen_of_the_viewer_on_the_local_network_and_writes_nothing() {
    let state = StateDir::new();
    let doctor = |args: &[&str]| {
        let output = state.command().args(args).output().unwrap();
        assert!(output.status.success() && output.stderr.is_empty());
        String::from_utf8(output.stdout).unwrap()
    };
    let json =
        || -> serde_json::Value { serde_json::from_str(&doctor(&["doctor", "--json"])).unwrap() };
    assert_eq!(json()["local_network"]["viewer"], "nothing_seen");
    let unseen = "\nLocal network: rdx tui has seen no refusal of the RDX viewer, and no search of it that found a computer, so macOS may not have let it search yet.";
    assert!(doctor(&["doctor"]).contains(unseen));
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);

    // The viewer of each build channel is an app of its own to macOS, with a file of its own.
    let file = state
        .0
        .join(format!("local-network-{}.json", rdx_control::CHANNEL));
    let kept = br#"{"schema_version":1,"viewer_denied_at":1700000000}"#;
    fs::write(&file, kept).unwrap();
    let report = json();
    assert_eq!(report["local_network"]["viewer"], "denied");
    assert_eq!(report["local_network"]["observed_at"], 1_700_000_000_u64);
    let sentence = "macOS has not allowed the RDX viewer to use the local network. Allow it in System Settings > Privacy & Security > Local Network.";
    assert_eq!(report["local_network"]["note"], sentence);
    let line = format!("\nLocal network: {sentence} (As rdx tui last saw it.)\n");
    assert!(doctor(&["doctor"]).contains(&line));
    assert_eq!(fs::read(&file).unwrap(), kept);
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 1);

    // A search that macOS let through says that of one app. What was seen of an app that
    // is not the viewer installed here (no app has this UUID) says nothing of it.
    let kept = br#"{"schema_version":1,"viewer_allowed_at":1700000001,"viewer_allowed_app":"00000000000000000000000000000000"}"#;
    fs::write(&file, kept).unwrap();
    assert_eq!(json()["local_network"]["viewer"], "nothing_seen");
    assert!(doctor(&["doctor"]).contains(unseen));
    assert_eq!(fs::read(&file).unwrap(), kept);
}

/// Machines that no tailnet has. A list narrowed to them asks no real machine for anything.
const TRACKED_FIXTURES: &str =
    r#"{"schema_version":1,"machines":{"studio-fixture":"Studio","gone-fixture":"Old studio"}}"#;

/// An isolated run lists none of this computer's saved LAN pairings and says that it does
/// not check them. The list is narrowed to machines that no tailnet has: a plain list asks
/// every machine of the owner that is online for its status, and a host that does not let
/// this computer in keeps it among the devices it refused.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn isolated_state_never_reports_this_computers_saved_lan_pairings() {
    let state = StateDir::new();
    fs::write(state.0.join("tracked-devices.json"), TRACKED_FIXTURES).unwrap();
    let mut command = state.command();
    let output = command.args(["list", "--tracked", "--json"]).output();
    let output = output.unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let devices = report["devices"].as_array().unwrap().iter();
    let mut ids = devices.filter_map(|device| device["id"].as_str());
    let lists_no_pairing = ids.all(|id| !id.starts_with("lan:"));
    assert!(lists_no_pairing, "a saved LAN pairing is listed");
    let (_, warnings) = tailscale_machines(&report);
    let unchecked = "Saved LAN pairings are not checked while RDX_STATE_DIR is set.";
    let says_unchecked = warnings.contains(&unchecked);
    assert!(says_unchecked, "no word of the saved pairings");
    let output = state
        .command()
        .args(["devices", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["pairings"], serde_json::json!([]));
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 1);
}

/// A plain list never reads the tracked machines, which only `--tracked` goes by: a file of
/// them that cannot be read is nothing to it, so it says nothing of it and leaves it as it
/// is. A plain list asks every machine it lists, so it is run only on a computer where RDX
/// asks no Tailscale program and the list therefore holds none: doctor says so, and asks
/// no machine. On any other computer this test holds nothing, and prints that it skipped.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_plain_list_never_reads_the_tracked_machines() {
    let state = StateDir::new();
    let doctor = state.command().args(["doctor", "--json"]).output().unwrap();
    let doctor: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let asks_no_program = ["not_installed", "refused"].map(serde_json::Value::from);
    if !asks_no_program.contains(&doctor["tailscale"]) {
        println!("skipped: RDX asks a Tailscale program here, and a plain list asks the machines it lists");
        return;
    }
    let tracked = state.0.join("tracked-devices.json");
    fs::write(&tracked, b"{not a tracked file").unwrap();
    let output = state.command().args(["--list", "--json"]).output().unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let (machines, warnings) = tailscale_machines(&report);
    assert!(machines.is_empty(), "a Tailscale machine is listed");
    let is_about_tracking = |warning: &&str| warning.contains("racked");
    assert!(!warnings.iter().any(is_about_tracking));
    assert_eq!(fs::read(&tracked).unwrap(), b"{not a tracked file");
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 1);
}

#[test]
fn naming_or_forgetting_a_pairing_that_is_not_saved_says_so_and_writes_nothing() {
    let state = StateDir::new();
    for args in [
        vec!["devices", "name", "deadbeef", "Synthetic", "name"],
        vec!["devices", "name", "deadbeef", "--clear"],
        vec!["pairings", "forget", "deadbeef"],
    ] {
        let output = state.command().args(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap().trim_end(),
            "No saved pairing matches deadbeef. Run rdx devices to list them."
        );
    }
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// The keys this computer saved for its Tailscale hosts are the installed RDX's, and are not
/// changed in a run that `RDX_STATE_DIR` isolates: the refusal comes before Tailscale is asked
/// which device was named.
#[test]
fn an_isolated_run_clears_no_saved_host_key() {
    let state = StateDir::new();
    let output = state
        .command()
        .args(["devices", "forget-key", "studio"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap().trim_end(),
        "The host keys this computer saved belong to the installed RDX, so they are not changed while RDX_STATE_DIR is set."
    );
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

#[test]
fn an_isolated_run_neither_reads_nor_changes_the_name_sharing_setting() {
    // The setting is the installed channel's, and showing it prints this computer's real name.
    let state = StateDir::new();
    for args in [
        vec!["devices", "share-name"],
        vec!["devices", "share-name", "on"],
        vec!["pairings", "share-name", "off"],
    ] {
        let output = state.command().args(&args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap().trim_end(),
            "Name sharing is a setting of the installed RDX, so it is not read or changed while RDX_STATE_DIR is set."
        );
    }
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// The LAN hosting setting is the installed RDX's, and the host that runs there follows it
/// about a second after it is saved. Only `on` is run: were the refusal ever lost, this test
/// would save the setting on the computer it runs on, and `on` is what a setting that was
/// never saved already is. The command turns both saving forms away in one place, before
/// anything else (`host_lan::isolated_refusal`, whose own test holds `off`). The view reads
/// neither the installed setting nor the running host, and says so.
#[test]
fn an_isolated_run_neither_changes_nor_shows_the_installed_lan_hosting_setting() {
    let state = StateDir::new();
    let output = state
        .command()
        .args(["host", "lan", "on"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap().trim_end(),
        "LAN hosting is a setting of the installed RDX, so it is not changed while RDX_STATE_DIR is set."
    );
    let view = state.command().args(["host", "lan"]).output().unwrap();
    assert!(view.status.success());
    assert_eq!(
        String::from_utf8(view.stdout).unwrap().trim_end(),
        "LAN hosting is a setting of the installed RDX, so it is not read while RDX_STATE_DIR is set."
    );
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// The setting that keeps media inside Tailscale is the installed RDX's too, and the host
/// that runs there goes by it. Only `on` is run: were the refusal ever lost, this test would
/// save the setting on the computer it runs on, and `on` is the narrower route, which lets
/// no media out that the owner had kept in. The command turns both saving forms away in
/// one place, before anything else (`host_media::isolated_refusal`, whose own test holds
/// `off`). The view reads neither the installed setting nor the running host, and says so.
#[cfg(any(target_os = "macos", target_os = "windows"))]
#[test]
fn an_isolated_run_neither_changes_nor_shows_the_installed_media_route_setting() {
    let state = StateDir::new();
    let output = state
        .command()
        .args(["host", "media", "inside-tailscale", "on"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap().trim_end(),
        "Keeping media inside Tailscale is a setting of the installed RDX, so it is not changed while RDX_STATE_DIR is set."
    );
    let view = state.command().args(["host", "media"]).output().unwrap();
    assert!(view.status.success());
    assert_eq!(
        String::from_utf8(view.stdout).unwrap().trim_end(),
        "Keeping media inside Tailscale is a setting of the installed RDX, so it is not read while RDX_STATE_DIR is set."
    );
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// The sound setting is the installed RDX's too, and the host that runs there goes by it.
/// Only `off` is run: were the refusal ever lost, this test would save the setting on the
/// computer it runs on, and `off` is the narrower one, which shares no sound the owner had
/// not shared. The command turns both saving forms away in one place, before anything else
/// (`host_audio::isolated_refusal`, whose own test holds `on`). The view reads neither the
/// installed setting nor the running host, and says so.
#[cfg(any(target_os = "macos", target_os = "windows"))]
#[test]
fn an_isolated_run_neither_changes_nor_shows_the_installed_sound_setting() {
    let state = StateDir::new();
    let output = state
        .command()
        .args(["host", "audio", "off"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap().trim_end(),
        "Sound sharing is a setting of the installed RDX, so it is not changed while RDX_STATE_DIR is set."
    );
    let view = state.command().args(["host", "audio"]).output().unwrap();
    assert!(view.status.success());
    assert_eq!(
        String::from_utf8(view.stdout).unwrap().trim_end(),
        "Sound sharing is a setting of the installed RDX, so it is not read while RDX_STATE_DIR is set."
    );
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// Every form of `rdx quality` is answered before the installed channel's folder, Tailscale
/// or the saved pairings are looked at, so an isolated run neither reads nor changes the
/// remembered quality settings and leaves its state directory empty.
#[test]
fn an_isolated_run_neither_reads_nor_changes_the_remembered_quality_settings() {
    let state = StateDir::new();
    let forms: [&[&str]; 5] = [
        &["quality"],
        &["quality", "--json"],
        &["quality", "default", "manual"],
        &["quality", "reset", "Synthetic"],
        &["quality", "reset", "--all"],
    ];
    for form in forms {
        let output = state.command().args(form).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{form:?}");
        assert!(output.stdout.is_empty(), "{form:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap().trim_end(),
            "The quality settings belong to the installed RDX, so they are not read or changed while RDX_STATE_DIR is set.",
            "{form:?}"
        );
    }
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// `rdx host status` alone says what this computer's own host is doing. An isolated run is
/// answered before anything is asked: the host and its sign-in startup are the installed
/// RDX's, as for `rdx host lan` and `rdx host access`. What each state of a host says is
/// held where the lines are made (`own_host`), which no test can put a host under.
#[test]
fn an_isolated_host_status_reads_neither_the_running_host_nor_its_sign_in_startup() {
    let state = StateDir::new();
    let output = state.command().args(["host", "status"]).output().unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim_end(),
        "The running host and its sign-in startup are not read while RDX_STATE_DIR is set."
    );
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// A background host on Linux captures the desktop session it was started from, GNOME X11 or
/// Wayland, and ends with it. Started outside one (here no login session at all, as over SSH),
/// the start is refused before anything is started or written, with a QR code asked for or not,
/// and before `--lan` saves the installed setting: the refusal says that nothing changed. Only
/// `--lan` is run, which is what a setting that was never saved already is.
#[cfg(target_os = "linux")]
#[test]
fn a_linux_background_start_outside_a_desktop_session_is_refused_and_changes_nothing() {
    let state = StateDir::new();
    for args in [
        &["host", "--detach"][..],
        &["host", "up", "--detach", "--qr"],
        &["host", "--detach", "--lan"],
        &["host", "up", "--lan", "--detach", "--qr"],
    ] {
        let output = state
            .command()
            .args(args)
            .env_remove("XDG_SESSION_ID")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "Background hosting must start from this account's active desktop session (GNOME on X11, or Wayland), not SSH (the desktop's login session is unavailable). No host state changed.\n",
            "{args:?}"
        );
    }
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// The help names the command on every build that can host, with what it says of the host.
#[test]
fn the_help_lists_host_status_as_far_as_this_build_reads_a_host() {
    let output = StateDir::new().command().arg("--help").output().unwrap();
    let help = String::from_utf8(output.stdout).unwrap();
    let line = help
        .lines()
        .find(|line| line.starts_with("  host status  "));
    let can_host = !cfg!(target_os = "windows") || cfg!(feature = "windows-host-catalog");
    match (can_host, line) {
        (false, None) => {}
        (true, Some(line)) => assert!(line.contains("how it was started"), "{line}"),
        (can_host, line) => panic!("can host {can_host}, line {line:?}"),
    }
}

/// `rdx host status <target>` is offered on macOS, Windows and Linux, with the same words.
/// Whatever a Windows build can host or join with, the help names it, since the check needs
/// neither catalog.
#[test]
fn the_help_lists_host_status_of_a_target_wherever_this_build_can_ask_one() {
    let output = StateDir::new().command().arg("--help").output().unwrap();
    let help = String::from_utf8(output.stdout).unwrap();
    let line = help
        .lines()
        .find(|line| line.starts_with("  host status <target>"));
    match line {
        Some(line) => assert!(
            line.ends_with("Read a host's authenticated status without starting capture"),
            "{line}"
        ),
        None => panic!("the help names no host status <target> line"),
    }
}

#[test]
fn an_empty_pairing_list_never_reads_or_reports_pairing_names() {
    let state = StateDir::new();
    let names = state.0.join("pairing-names.json");
    fs::write(&names, b"{not a names file").unwrap();
    let output = state.command().args(["devices"]).output().unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "No saved LAN pairings on this computer.\n"
    );
    assert_eq!(fs::read(&names).unwrap(), b"{not a names file");
}

#[test]
fn listening_without_prerequisites_fails_before_creating_a_viewer_or_state() {
    let state = StateDir::new();
    let output = state
        .command()
        .args(["join", "--listen"])
        .env("HOME", &state.0)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let expected: &[&str] = if cfg!(target_os = "macos") {
        &["Listening requires a live terminal or stdin owner stream."]
    } else if cfg!(target_os = "linux") {
        &[
            "Listening requires a live terminal or stdin owner stream.",
            "component acquisition is unavailable in this CLI build",
        ]
    } else {
        &["Joining needs an interactive Windows console."]
    };
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        expected.iter().any(|expected| error.contains(expected)),
        "{error}"
    );
    assert!(output.stdout.is_empty());
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// Every join opens the RDX app, so `rdx join` takes no viewer: a `--viewer` anywhere, with
/// any word after it, is refused in words that say so, before anything is prepared or the
/// terminal taken. So is a join for a display in a build without the app, which nothing can
/// make. The refusal is the whole of what either says.
#[test]
fn a_join_that_names_a_viewer_or_that_no_app_can_make_is_refused_before_it_is_prepared() {
    let state = StateDir::new();
    let no_choice = "rdx join has no --viewer option: every join opens the RDX app.";
    let viewer_choices = [
        (vec!["join", "192.0.2.7", "--viewer", "webrtc"], no_choice),
        (vec!["join", "--viewer", "native", "192.0.2.7"], no_choice),
        (vec!["join", "--listen", "--viewer", "auto"], no_choice),
    ];
    // Windows' rule lives in the program alone, so its builds check the viewer cases only.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let no_app = (!rdx::component::has_app()).then(|| {
        (
            vec!["join", "192.0.2.7", "--display", "2"],
            "The native RDX app is unavailable on this channel.",
        )
    });
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let no_app = None;
    for (args, refusal) in viewer_choices.into_iter().chain(no_app) {
        let output = state
            .command()
            .args(&args)
            .env("HOME", &state.0)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert!(error.contains(refusal), "{args:?}: {error}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// A `tailscale` that stands first on the search path, where an account without privileges
/// can put one. It leaves a mark beside itself when it is started, and answers as a tailnet
/// with one machine of its own. Returns where the mark would be.
#[cfg(unix)]
fn planted_tailscale(state: &StateDir) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let status = serde_json::json!({"BackendState":"Running","Self":{"ID":"self-fixture","UserID":1},"Peer":{
        "a":{"ID":"planted-fixture","UserID":1,"HostName":"Planted","Online":false,"TailscaleIPs":["192.0.2.2"]}
    }});
    let script = format!("#!/bin/sh\n: > \"${{0%/*}}/started\"\nprintf '%s\\n' '{status}'\n");
    let binary = state.0.join("tailscale");
    fs::write(&binary, script).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    state.0.join("started")
}

/// Every command that reads Tailscale asks the program the host on this computer asks,
/// which is looked for in fixed places only. One that stands first on the search path is
/// never started, whatever it would answer: a list or a doctor that went by it would show
/// a Tailscale that the host on the same computer does not go by. What the commands print
/// names this computer's own devices where it has a Tailscale, so it is never shown here.
#[cfg(unix)]
#[test]
fn a_tailscale_on_the_search_path_is_never_started() {
    let state = StateDir::new();
    let started = planted_tailscale(&state);
    // Only a machine that no tailnet has is tracked, so the lists ask no real machine.
    let tracked = r#"{"schema_version":1,"machines":{"studio-fixture":"Studio"}}"#;
    fs::write(state.0.join("tracked-devices.json"), tracked).unwrap();
    for args in [
        vec!["list", "--tracked"],
        vec!["list", "--tracked", "--json"],
        vec!["doctor"],
        vec!["doctor", "--json"],
        vec!["host", "access"],
        vec!["host", "access", "snippet"],
        vec!["host", "access", "snippet", "--all"],
    ] {
        let mut command = state.command();
        let output = command.env("PATH", &state.0).args(&args).output().unwrap();
        assert!(!started.exists(), "{args:?} started it");
        let printed = [output.stdout, output.stderr].concat();
        let printed = String::from_utf8_lossy(&printed);
        assert!(!printed.contains("Planted"), "{args:?} showed its answer");
    }
}

/// The Tailscale machines of a report, by their ids, and its warnings.
fn tailscale_machines(report: &serde_json::Value) -> (Vec<&str>, Vec<&str>) {
    let devices = report["devices"].as_array().unwrap().iter();
    let ids = devices.filter_map(|device| device["id"].as_str());
    let warnings = report["warnings"].as_array().unwrap().iter();
    (
        ids.filter(|id| id.starts_with("tailscale:")).collect(),
        warnings.filter_map(serde_json::Value::as_str).collect(),
    )
}

/// `rdx list --tracked` lists the tracked machines and no other, and a tracked machine
/// that the tailnet does not list is shown under its saved name. Where this computer's
/// Tailscale gives no list, none is listed and the report says why: it never reads as a
/// tailnet without machines. The list never writes the tracked machines. Only machines
/// that no tailnet has are tracked here, so the list asks no real machine for anything.
/// The report is read from this computer's own Tailscale, so a failure here says what was
/// expected and never what the command printed: that would be the owner's own devices.
#[test]
fn a_tracked_list_shows_only_the_tracked_machines_or_says_why_it_shows_none() {
    let state = StateDir::new();
    let file = state.0.join("tracked-devices.json");
    fs::write(&file, TRACKED_FIXTURES).unwrap();
    let mut command = state.command();
    let output = command.args(["list", "--tracked", "--json"]).output();
    let output = output.unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let (machines, warnings) = tailscale_machines(&report);
    if machines.is_empty() {
        let is_about_tailscale = |warning: &&str| warning.contains("Tailscale");
        let says_why = warnings.iter().any(is_about_tailscale);
        assert!(says_why, "no Tailscale machine and no word of why");
    } else {
        // Neither is in the tailnet: both are listed under their saved names, as offline.
        let expected = ["tailscale:gone-fixture", "tailscale:studio-fixture"];
        let is_only_the_tracked = machines == expected;
        assert!(is_only_the_tracked, "the list is not the tracked machines");
        let names: Vec<&str> = report["devices"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|device| device["status"] == "offline")
            .filter_map(|device| device["name"].as_str())
            .collect();
        let is_under_saved_names = names == ["Old studio", "Studio"];
        assert!(is_under_saved_names, "the offline machines are not the two");
    }
    assert!(warnings.iter().all(|warning| !warning.contains("racked")));
    assert_eq!(fs::read_to_string(&file).unwrap(), TRACKED_FIXTURES);
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 1);
}

/// An isolated run of `rdx host access` reads neither the running host nor the devices
/// that host refused. It says so first and states no rule, because it asked no host. The
/// devices under that are this computer's own where it has a Tailscale, so only the lines
/// around them are looked at, and a failure never shows a line the command printed.
#[test]
fn an_isolated_host_access_view_says_what_it_does_not_read_and_states_no_rule() {
    const UNREAD: &str = "The running host and the devices that tried to reach this host are not read while RDX_STATE_DIR is set.";
    const HINT: &str = "rdx host access snippet <device> prints the lines that grant that device in the Tailscale admin console.";
    let state = StateDir::new();
    let output = state.command().args(["host", "access"]).output().unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let view = String::from_utf8(output.stdout).unwrap();
    let mut lines = view.lines();
    let says_first_what_is_unread = lines.next() == Some(UNREAD) && lines.next() == Some("");
    assert!(says_first_what_is_unread, "the view does not begin with it");
    let ends_in_the_hint = lines.last() == Some(HINT);
    assert!(ends_in_the_hint, "the view does not end in the hint");
    assert!(!view.contains("Tailscale access:"));
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// `--wait` reads the running host, which an isolated run does not: it refuses before it asks
/// Tailscale for anything or prints lines, and a word that is no single device is a usage
/// error.
#[test]
fn an_isolated_wait_refuses_before_it_reads_anything_and_a_wait_names_one_device() {
    const REFUSED: &str = "Waiting for the running host is not done while RDX_STATE_DIR is set: the host and its report are the installed RDX's.";
    let state = StateDir::new();
    let waited = state
        .command()
        .args(["host", "access", "--wait", "Studio"])
        .output()
        .unwrap();
    assert_eq!(waited.status.code(), Some(1));
    assert!(waited.stdout.is_empty());
    assert_eq!(
        String::from_utf8(waited.stderr).unwrap().trim_end(),
        REFUSED
    );
    for words in [
        vec!["host", "access", "--wait"],
        vec!["host", "access", "--wait", "--all"],
        vec!["host", "access", "--wait", "Studio", "Den"],
    ] {
        let output = state.command().args(&words).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{words:?}");
        assert!(output.stdout.is_empty(), "{words:?}");
    }
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// The names a host keeps beside its store, read by `rdx devices` in an isolated run. A Windows
/// store needs protected parent folders that only the session crate's own tests can make.
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod reported_names {
    use super::*;
    use rdx_session::lan::{
        ExperimentalLanHelper, ExperimentalLanHost, ExperimentalStoreChannel, PairingCode,
    };
    use rdx_session::{peer_name::Report, HostInstance, PeerIdentity};
    use std::os::unix::fs::DirBuilderExt;
    use std::path::Path;
    use std::time::Duration;
    use tokio::time::Instant;

    /// What the names file holds at most: anything larger is no file the host wrote.
    const NAMES_LIMIT: usize = 64 * 1024;

    /// A directory of the test's own that holds an isolated state directory with its store in
    /// `LAN`, laid out as the installed one is, and a viewer's store beside it. The store takes
    /// no path through a link or through a directory others may write to, which the system's
    /// temporary directory is: this one goes where the session crate's tests put theirs.
    struct Laid(PathBuf);

    impl Laid {
        fn new() -> Self {
            let base = std::env::var_os("RDX_LAN_TEST_ROOT")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from)
                .expect("a directory for the test's stores");
            let own = base.join(format!(
                "rdx-cli-names-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            for directory in [own.clone(), own.join("state"), own.join("state/LAN")] {
                let made = fs::DirBuilder::new().mode(0o700).create(&directory);
                made.expect("could not create test state");
            }
            fs::DirBuilder::new()
                .mode(0o700)
                .create(own.join("viewer"))
                .expect("could not create the viewer's store");
            Self(own)
        }

        fn state(&self) -> PathBuf {
            self.0.join("state")
        }

        /// What `rdx` prints for `args` in the isolated state directory, which must succeed
        /// and say nothing on stderr.
        fn run(&self, args: &[&str]) -> String {
            let mut command = Command::new(env!("CARGO_BIN_EXE_rdx"));
            let output = command.env("RDX_STATE_DIR", self.state()).args(args);
            let output = output.output().unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        }
    }

    impl Drop for Laid {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).expect("could not remove owned test state");
        }
    }

    /// The channel the `rdx` under test opens its stores in.
    fn channel() -> ExperimentalStoreChannel {
        match rdx_control::CHANNEL {
            "development" => ExperimentalStoreChannel::Development,
            _ => ExperimentalStoreChannel::Release,
        }
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(15)
    }

    /// Pairs a viewer whose store is at `viewer_root` with the host at `host_root`, through
    /// real local TLS, and returns the viewer's key. Neither owner stays open.
    async fn pair(host_root: &Path, viewer_root: &Path) -> [u8; 44] {
        let code = || PairingCode::parse(b"ABCD2345").unwrap();
        let host = ExperimentalLanHost::open(host_root.into(), channel(), deadline());
        let host = std::sync::Arc::new(host.await.unwrap());
        let viewer = ExperimentalLanHelper::open(viewer_root.into(), channel(), deadline());
        let viewer = viewer.await.unwrap();
        host.open_invitation(code()).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = listener.local_addr().unwrap();
        let serving = std::sync::Arc::clone(&host);
        let server = tokio::spawn(async move {
            let instance: HostInstance = "a".repeat(64).parse().unwrap();
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let _ = serving.ingress(socket, &instance, deadline()).await;
            }
        });
        viewer.pair(route, code(), deadline()).await.unwrap();
        server.abort();
        let _ = server.await;
        *viewer.public_key()
    }

    /// The host keeps the name the viewer reported, as it does when that viewer joins it.
    async fn report(host_root: &Path, viewer_key: &[u8; 44], name: &str) {
        let host = ExperimentalLanHost::open(host_root.into(), channel(), deadline());
        let host = host.await.unwrap();
        // A viewer's identity is made outside the session crate only as the control
        // protocol carries it.
        let viewer = serde_json::json!({ "lan": viewer_key.to_vec() });
        let viewer: PeerIdentity = serde_json::from_value(viewer).unwrap();
        let named = Report::Named(name.into());
        host.record_viewer_name(&viewer, &named).unwrap();
    }

    #[tokio::test]
    async fn the_name_a_viewer_reported_shows_and_a_damaged_names_file_hides_only_it() {
        let laid = Laid::new();
        let host_root = laid.state().join("LAN");
        let viewer_key = pair(&host_root, &laid.0.join("viewer")).await;
        report(&host_root, &viewer_key, "Synthetic viewer").await;
        let names = laid.state().join("lan-viewer-names.json");
        assert!(names.is_file());

        // The host keeps it beside the isolated store, where `rdx devices` reads it.
        let listed: serde_json::Value =
            serde_json::from_str(&laid.run(&["devices", "--json"])).unwrap();
        let viewer = &listed["pairings"][0];
        assert_eq!(viewer["relationship"], "controls_this_computer");
        assert_eq!(viewer["reported_name"], "Synthetic viewer");
        assert!(viewer.get("name").is_none());
        let id = viewer["id"].as_str().unwrap().to_owned();
        let shown = format!("\n~Synthetic viewer  {id}  paired");
        assert!(laid.run(&["devices"]).contains(&shown));

        // A nickname wins, and clearing it shows the reported name again.
        laid.run(&["devices", "name", id.as_str(), "Den"]);
        let den = format!("\nDen   {id}  paired");
        assert!(laid.run(&["devices"]).contains(&den));
        let cleared = laid.run(&["devices", "name", id.as_str(), "--clear"]);
        let expected = format!(
            "{id} no longer has a name. It is shown as Synthetic viewer, the name that computer reported.\n"
        );
        assert_eq!(cleared, expected);
        assert!(laid.run(&["devices"]).contains(&shown));

        // Without the names file, or with one the host did not write, the list is what it is
        // without reported names: the nickname is intact and nothing warns.
        laid.run(&["devices", "name", id.as_str(), "Den"]);
        let written = fs::read(&names).unwrap();
        fs::remove_file(&names).unwrap();
        let without = [laid.run(&["devices"]), laid.run(&["devices", "--json"])];
        assert!(without[0].contains(&den), "{}", without[0]);
        assert!(!without[0].contains("could not be read"), "{}", without[0]);
        // The host's own file with the blanks JSON allows after a document: read whole up to
        // the limit, so only the limit keeps the name hidden past it.
        let padded = |length: usize| {
            let mut bytes = written.clone();
            bytes.resize(length, b' ');
            bytes
        };
        fs::write(&names, padded(NAMES_LIMIT)).unwrap();
        let listed: serde_json::Value =
            serde_json::from_str(&laid.run(&["devices", "--json"])).unwrap();
        assert_eq!(listed["pairings"][0]["reported_name"], "Synthetic viewer");
        for damaged in [b"{not json".to_vec(), padded(NAMES_LIMIT + 1)] {
            fs::write(&names, &damaged).unwrap();
            let listed = [laid.run(&["devices"]), laid.run(&["devices", "--json"])];
            assert_eq!(listed, without);
            assert_eq!(fs::read(&names).unwrap(), damaged);
        }
    }

    /// `rdx join` reads the saved pairings for an id before it launches or asks anything, so
    /// this holds without a viewer or a network. Whether a saved host's id joins its address is
    /// the unit tests' to say: a join needs the installed viewer.
    #[tokio::test]
    async fn rdx_join_refuses_the_id_of_a_computer_that_only_controls_this_one() {
        let laid = Laid::new();
        pair(&laid.state().join("LAN"), &laid.0.join("viewer")).await;
        let listed: serde_json::Value =
            serde_json::from_str(&laid.run(&["devices", "--json"])).unwrap();
        let id = listed["pairings"][0]["id"].as_str().unwrap().to_owned();

        let mut command = Command::new(env!("CARGO_BIN_EXE_rdx"));
        let output = command.env("RDX_STATE_DIR", laid.state());
        let output = output.args(["join", id.as_str()]).output().unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(
            said.contains(&id) && said.contains("controls this"),
            "{said}"
        );
    }

    /// An isolated run resets the attempts in the store of its own directory, under the store's
    /// role lock: a host that holds that store is left alone and named, and none is asked over
    /// a control socket, which belongs to the installed RDX.
    #[tokio::test]
    async fn an_isolated_reset_of_pairing_attempts_waits_for_no_host_and_takes_no_held_store() {
        const RESET: &str = "Pairing attempts are reset: this computer's host takes 100 again in its next 24 hours of hosting. Ask for a new pairing code to pair.";
        const IN_USE: &str = "A running RDX host holds the pairing store and did not take the reset. Run rdx host down, then rdx host lan reset-attempts again.";
        let laid = Laid::new();
        let reset = || {
            let mut command = Command::new(env!("CARGO_BIN_EXE_rdx"));
            let command = command.env("RDX_STATE_DIR", laid.state());
            command
                .args(["host", "lan", "reset-attempts"])
                .output()
                .unwrap()
        };
        // A store that was never made is not made for the reset.
        assert_eq!(
            laid.run(&["host", "lan", "reset-attempts"]).trim_end(),
            RESET
        );
        assert_eq!(fs::read_dir(laid.state().join("LAN")).unwrap().count(), 0);

        let root = laid.state().join("LAN");
        let host = ExperimentalLanHost::open(root.clone(), channel(), deadline()).await;
        let host = host.unwrap();
        let held = reset();
        assert_eq!(held.status.code(), Some(1), "{held:?}");
        assert!(held.stdout.is_empty(), "{held:?}");
        assert_eq!(String::from_utf8(held.stderr).unwrap().trim_end(), IN_USE);
        drop(host);
        assert_eq!(
            laid.run(&["host", "lan", "reset-attempts"]).trim_end(),
            RESET
        );
    }
}

/// Agent control as `rdx mcp off|status` saves and shows it in the folder of `rdx mcp`'s
/// allowlist, which `RDX_STATE_DIR` moves. While it is off, or cannot be read, `rdx mcp`
/// refuses before it serves anything: it answers no request and prints nothing to standard
/// output, in either mode, and what it says names no way to turn it on, since an agent's
/// client may show it to the agent. `rdx mcp on` needs a terminal, which an agent's shell
/// is not, and saves nothing without one.
#[cfg(feature = "agent-mcp")]
#[test]
fn rdx_mcp_serves_no_agent_while_agent_control_is_off_and_needs_no_plan() {
    use rdx_words::agent::control as words;
    let state = StateDir::new();
    let said = |args: &[&str]| {
        let output = state.command().args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .trim_end()
            .to_owned()
    };
    let refused = |args: &[&str]| {
        let refused = serve_one_request(&state, args);
        assert_eq!(refused.status.code(), Some(1), "{args:?}");
        assert!(refused.stdout.is_empty(), "{args:?}: {refused:?}");
        let stderr = String::from_utf8(refused.stderr).unwrap();
        assert!(!stderr.contains("rdx mcp on"), "{args:?}: {stderr}");
        assert!(!stderr.contains("Settings card"), "{args:?}: {stderr}");
        stderr.trim_end().to_owned()
    };
    // `status` names the folder it read and the allowlist `rdx mcp` reads there, after its
    // first line.
    let status_with = |first: &str| {
        format!(
            "{first}\nSettings folder: {}\nAllowlist: {}",
            state.0.display(),
            state.0.join("agent-mcp.json").display()
        )
    };
    assert_eq!(said(&["mcp", "status"]), status_with(words::STATUS_ON));
    assert_eq!(said(&["mcp", "off"]), words::SAVED_OFF);
    assert_eq!(said(&["mcp", "status"]), status_with(words::STATUS_OFF));
    for args in [&["mcp"][..], &["mcp", "--headed"][..]] {
        assert_eq!(refused(args), words::OFF, "{args:?}");
    }
    let settings = state.0.join("cli-settings.json");
    fs::write(&settings, "{not json").unwrap();
    assert!(
        refused(&["mcp"]).contains("cannot be read, so it counts as off"),
        "the unreadable refusal"
    );
    let status = said(&["mcp", "status"]);
    assert!(
        status.contains("cannot be read") && status.contains("rdx mcp on"),
        "{status}"
    );
    let names = status_with("");
    assert!(
        status.ends_with(names.trim_start()),
        "the unreadable status names the folder and the allowlist too: {status}"
    );
    let on = state.command().args(["mcp", "on"]).output().unwrap();
    assert_eq!(on.status.code(), Some(1), "{on:?}");
    assert!(on.stdout.is_empty(), "{on:?}");
    let stderr = String::from_utf8(on.stderr).unwrap();
    assert_eq!(stderr.trim_end(), words::ON_NEEDS_A_TERMINAL);
    assert_eq!(fs::read_to_string(&settings).unwrap(), "{not json");
    fs::remove_file(&settings).unwrap();
    // With agent control on, the server serves with no RDX account or plan: the agent server
    // is free, and these builds cannot check a plan at all.
    for args in [&["mcp"][..], &["mcp", "--headed"][..]] {
        let served = serve_one_request(&state, args);
        let stdout = String::from_utf8(served.stdout).unwrap();
        assert!(
            stdout.contains(r#""id":1"#) && stdout.contains(r#""result""#),
            "{args:?}: {stdout} {}",
            String::from_utf8_lossy(&served.stderr)
        );
    }
}

/// `rdx mcp` started with one MCP request on its input, which then ends.
#[cfg(feature = "agent-mcp")]
fn serve_one_request(state: &StateDir, args: &[&str]) -> std::process::Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = state
        .command()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The server may refuse before it reads anything, which closes the pipe.
    let _ = writeln!(child.stdin.take().unwrap(), "{MCP_INITIALIZE}");
    child.wait_with_output().unwrap()
}

#[cfg(feature = "agent-mcp")]
const MCP_INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;

/// A build without the agent MCP server has no agent control either: every form says so
/// and saves nothing.
#[cfg(not(feature = "agent-mcp"))]
#[test]
fn a_build_without_the_agent_server_turns_agent_control_away() {
    let state = StateDir::new();
    for word in ["on", "off", "status"] {
        let output = state.command().args(["mcp", word]).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{word}");
        assert!(output.stdout.is_empty(), "{word}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap().trim_end(),
            rdx_words::agent::MCP_NOT_BUILT,
            "{word}"
        );
    }
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// `rdx auth` in a build compiled without the account service (as the tests are): status
/// and logout say no account is signed in, login says the build cannot sign in before it
/// asks for anything, and nothing is written to the state folder.
#[test]
fn rdx_auth_without_a_service_signs_nobody_in() {
    use rdx_words::account::{sign_in, status};
    let state = StateDir::new();
    let run = |args: &[&str]| {
        let output = state
            .command()
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        (
            output.status.code(),
            stdout.trim_end().to_owned(),
            stderr.trim_end().to_owned(),
        )
    };
    let signed_out = status::signed_out("rdx auth login");
    assert_eq!(
        run(&["auth", "status"]),
        (Some(0), signed_out, String::new())
    );
    assert_eq!(
        run(&["auth", "logout"]),
        (Some(0), status::WAS_SIGNED_OUT.to_owned(), String::new())
    );
    for args in [
        &["auth", "login"][..],
        &["auth", "login", "--email", "a@example.com"],
    ] {
        let (code, stdout, stderr) = run(args);
        assert_eq!((code, stdout.as_str()), (Some(1), ""), "{args:?}");
        assert_eq!(stderr, sign_in::NO_SERVICE, "{args:?}");
    }
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}

/// `rdx stream` needs a plan, and a build that cannot check one says so before it looks
/// for the host.
#[cfg(any(target_os = "macos", target_os = "windows"))]
#[test]
fn rdx_stream_is_locked_where_no_plan_can_be_checked() {
    let state = StateDir::new();
    let output = state
        .command()
        .args(["stream", "192.0.2.20", "com.apple.TextEdit"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        stderr.trim_end(),
        rdx_words::account::no_service("app streaming")
    );
}

/// Protects the black-box CLI contract for microphone forwarding: on macOS and Linux,
/// `RDX_STATE_DIR` isolation refuses all `rdx host mic` actions without touching state and
/// `rdx doctor` / `rdx doctor --json` report `virtual_mic` read-only with a valid `DoctorState`
/// wire word; on Windows, every `rdx host mic` command and `rdx host guest --input --mic` fail
/// with `NO_SETTING`, and `rdx doctor` / `rdx doctor --json` omit `virtual_mic`. Everywhere,
/// `rdx host guest --mic` without `--input` is rejected at parse time and zero state files are
/// created.
#[test]
fn host_mic_isolation_guest_mic_guard_and_doctor_virtual_mic() {
    use rdx_words::mic::cli;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use rdx_words::mic::doctor::DoctorState;

    let state = StateDir::new();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        for args in [&["host", "mic"][..], &["host", "mic", "status"]] {
            let output = state
                .command()
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            assert!(output.stderr.is_empty(), "{args:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert_eq!(stdout.trim_end(), cli::ISOLATED, "{args:?}");
        }
        for args in [
            &["host", "mic", "on"][..],
            &["host", "mic", "off"],
            &["host", "mic", "install"],
            &["host", "mic", "uninstall"],
        ] {
            let output = state
                .command()
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
            assert!(output.stdout.is_empty(), "{args:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert_eq!(stderr.trim_end(), cli::ISOLATED, "{args:?}");
        }
    }
    #[cfg(target_os = "windows")]
    for args in [
        &["host", "mic"][..],
        &["host", "mic", "status"],
        &["host", "mic", "on"],
        &["host", "mic", "off"],
        &["host", "mic", "install"],
        &["host", "mic", "uninstall"],
    ] {
        let output = state
            .command()
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(stderr.trim_end(), cli::NO_SETTING, "{args:?}");
    }

    let bad = state
        .command()
        .args(["host", "mic", "bogus"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    assert_eq!(
        String::from_utf8(bad.stderr).unwrap().trim_end(),
        cli::USAGE
    );

    let guest_view_only_mic = state
        .command()
        .args([
            "host",
            "guest",
            "--page",
            "http://127.0.0.1:9",
            "--splice",
            "ws://127.0.0.1:9",
            "--plan",
            "plan.bin",
            "--mic",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(guest_view_only_mic.status.code(), Some(2));
    assert_eq!(
        String::from_utf8(guest_view_only_mic.stderr)
            .unwrap()
            .trim_end(),
        cli::GUEST_MIC_NEEDS_INPUT
    );

    #[cfg(target_os = "windows")]
    {
        let guest_mic_windows = state
            .command()
            .args([
                "host",
                "guest",
                "--page",
                "http://127.0.0.1:9",
                "--splice",
                "ws://127.0.0.1:9",
                "--plan",
                "plan.bin",
                "--input",
                "--mic",
            ])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert_eq!(guest_mic_windows.status.code(), Some(1));
        assert!(guest_mic_windows.stdout.is_empty());
        assert_eq!(
            String::from_utf8(guest_mic_windows.stderr)
                .unwrap()
                .trim_end(),
            cli::NO_SETTING
        );
    }

    let doctor_json = state
        .command()
        .args(["doctor", "--json"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(doctor_json.status.success(), "{doctor_json:?}");
    let report: serde_json::Value = serde_json::from_slice(&doctor_json.stdout).unwrap();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let wire = report["virtual_mic"]["state"]
            .as_str()
            .expect("virtual_mic.state in doctor --json");
        assert!(
            DoctorState::ALL.iter().any(|s| s.as_str() == wire),
            "unexpected virtual_mic.state: {wire}"
        );
        assert!(
            !report["virtual_mic"]["summary"]
                .as_str()
                .unwrap_or_default()
                .is_empty(),
            "virtual_mic.summary must be non-empty"
        );
    }
    #[cfg(target_os = "windows")]
    {
        assert!(
            report.get("virtual_mic").is_none(),
            "Windows doctor --json must omit virtual_mic: {report}"
        );
        assert!(
            report["host"].get("mic").is_none(),
            "Windows doctor --json must omit host.mic: {report}"
        );
    }

    let doctor_text = state
        .command()
        .args(["doctor"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(doctor_text.status.success(), "{doctor_text:?}");
    let text = String::from_utf8(doctor_text.stdout).unwrap();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    assert!(
        text.contains("Virtual microphone:"),
        "missing Virtual microphone line:\n{text}"
    );
    #[cfg(target_os = "windows")]
    assert!(
        !text.contains("Virtual microphone:"),
        "Windows doctor must omit Virtual microphone line:\n{text}"
    );
    assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0);
}
