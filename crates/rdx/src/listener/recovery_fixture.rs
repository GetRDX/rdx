use super::*;
use rdx_control::client_owner::{wire, OwnerInstance, SelectionId};
use serde::Deserialize;
use std::{
    fs::OpenOptions,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::PathBuf,
};

#[derive(Clone, Copy, Default, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Scenario {
    #[default]
    Recovery,
    SteadyVideo,
    DirectRecovery,
}

/// Which production direct join drives a `direct_recovery` run.
#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum DirectDriver {
    /// `rdx join`'s blocking state machine.
    #[default]
    Cli,
    /// The terminal interface's polled one, beside a discovery watch as the interface holds it.
    Interface,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    schema_version: u8,
    owner_socket: PathBuf,
    owner: OwnerInstance,
    route: String,
    instance: rdx_control::HostInstance,
    #[serde(default)]
    scenario: Scenario,
    #[serde(default)]
    direct_driver: DirectDriver,
}

impl Config {
    fn read() -> io::Result<Self> {
        let path = PathBuf::from(
            std::env::var_os("RDX_MANAGED_DRIVER_CONFIG")
                .ok_or_else(|| invalid("Managed driver configuration is required."))?,
        );
        if !path.is_absolute() {
            return Err(invalid(
                "Managed driver configuration path must be absolute.",
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        let uid = unsafe { libc::geteuid() };
        if !metadata.is_file()
            || metadata.uid() != uid
            || metadata.mode() & 0o7777 != 0o600
            || metadata.len() > 4096
        {
            return Err(invalid("Unsafe managed driver configuration."));
        }
        let mut bytes = Vec::new();
        file.take(4097).read_to_end(&mut bytes)?;
        if bytes.len() > 4096 {
            return Err(invalid(
                "Managed driver configuration exceeds its size limit.",
            ));
        }
        let config: Self = serde_json::from_slice(&bytes)
            .map_err(|_| invalid("Invalid managed driver configuration."))?;
        if config.schema_version != 1 || !config.owner_socket.is_absolute() {
            return Err(invalid("Invalid managed driver configuration."));
        }
        wire::validate_lan_route(&config.route)?;
        let parent = config
            .owner_socket
            .parent()
            .ok_or_else(|| invalid("Missing fixture owner directory."))?
            .canonicalize()?;
        // The installed runtime directory is `rdx-<channel>` in the account's own folder, or
        // `rdx-<uid>-<channel>` in /tmp where Linux gives the account none (`runtime_dir`).
        for channel in ["development", "release"] {
            if parent.file_name().is_some_and(|name| {
                name == std::ffi::OsStr::new(&format!("rdx-{uid}-{channel}"))
                    || name == std::ffi::OsStr::new(&format!("rdx-{channel}"))
            }) {
                return Err(invalid(
                    "Managed driver cannot use an installed owner endpoint.",
                ));
            }
        }
        Ok(config)
    }
}

struct ObservedOutput<W> {
    output: W,
    line: Vec<u8>,
    restored: usize,
    code_prompts: usize,
    displayed: usize,
}

impl<W: Write> Write for ObservedOutput<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.output.write(bytes)?;
        for byte in &bytes[..count] {
            if *byte == b'\n' {
                match self.line.as_slice() {
                    b"Connection restored." => self.restored += 1,
                    b"Enter the pairing code shown by the host:" => self.code_prompts += 1,
                    b"Type the eight-character code shown by the host:" => self.code_prompts += 1,
                    b"Remote desktop displayed." => self.displayed += 1,
                    b"Desktop displayed. The viewer now owns this session." => self.displayed += 1,
                    _ => (),
                }
                self.line.clear();
            } else {
                self.line.push(*byte);
                if self.line.len() > 4096 {
                    return Err(invalid(
                        "Managed driver output line exceeds its size limit.",
                    ));
                }
            }
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires coordinator-owned PTY and private RDX_MANAGED_DRIVER_CONFIG"]
async fn managed_media_recovery_driver() -> io::Result<()> {
    let config = Config::read()?;
    if matches!(config.scenario, Scenario::DirectRecovery) {
        return Err(invalid("Managed driver requires a managed scenario."));
    }
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Err(invalid(
            "Managed recovery driver requires a coordinator-owned PTY.",
        ));
    }
    let mut terminal = Terminal::capture(None)?;
    let connection = crate::owner_client::Connection::connect_for_test(
        &config.owner_socket,
        config.owner,
        &mut || terminal.check(),
    )?;
    let mut viewer = ManagedViewer::open_for_test(
        connection,
        wire::Target::Lan {
            route: config.route,
            saved: None,
            expected_instance: Some(config.instance),
        },
        &mut || terminal.check(),
    )?;
    let selected = Choice::Lan(wire::DiscoveryRow {
        selection: SelectionId::new()
            .map_err(|_| invalid("Could not create the fixture selection."))?,
        name: "Synthetic recovery host".into(),
        trust: wire::DiscoveryTrust::Unverified,
        saved: None,
    });
    let mut listener = Listener::new(State::Active(selected));
    let mut output = ObservedOutput {
        output: io::stdout().lock(),
        line: Vec::new(),
        restored: 0,
        code_prompts: 0,
        displayed: 0,
    };
    tokio::time::timeout(
        Duration::from_secs(75),
        run_viewer(&mut output, &mut terminal, &mut listener, &mut viewer, None),
    )
    .await
    .map_err(|_| invalid("Managed recovery driver exceeded its deadline."))??;
    let (expected_restored, expected_displayed) = match config.scenario {
        Scenario::Recovery => (1, 2),
        Scenario::SteadyVideo => (0, 1),
        Scenario::DirectRecovery => unreachable!(),
    };
    if output.restored != expected_restored
        || output.code_prompts != 1
        || output.displayed != expected_displayed
        || !terminal.alive
        || !matches!(listener.state, State::Draining)
        || viewer.outcome_for_test() != Some(ViewerOutcome::IntentionalDisconnect)
    {
        return Err(invalid(
            "Managed driver did not complete its configured session and Disconnect.",
        ));
    }
    let result = serde_json::json!({
        "schema_version": 1,
        "kind": "managed_driver_result",
        "scenario": config.scenario,
        "passed": true,
        "restored": output.restored,
        "code_prompts": output.code_prompts,
        "displayed": output.displayed,
        "outcome": "intentional_disconnect"
    });
    writeln!(output, "{result}")?;
    output.flush()
}

#[test]
#[ignore = "requires coordinator-owned PTY and private RDX_MANAGED_DRIVER_CONFIG"]
fn direct_media_recovery_driver() -> io::Result<()> {
    let config = Config::read()?;
    if !matches!(config.scenario, Scenario::DirectRecovery) {
        return Err(invalid("Direct driver requires direct_recovery scenario."));
    }
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Err(invalid(
            "Direct recovery driver requires a coordinator-owned PTY.",
        ));
    }
    let mut terminal = Terminal::capture(None)?;
    let mut connection = crate::owner_client::Connection::connect_for_test(
        &config.owner_socket,
        config.owner,
        &mut || terminal.check(),
    )?;
    let mut output = ObservedOutput {
        output: io::stdout().lock(),
        line: Vec::new(),
        restored: 0,
        code_prompts: 0,
        displayed: 0,
    };
    let mut current = None;
    let result = crate::installed_viewer::direct_for_test(
        &mut connection,
        wire::Target::Lan {
            route: config.route,
            saved: None,
            expected_instance: Some(config.instance),
        },
        &mut terminal,
        &mut output,
        &mut current,
    );
    terminal.end_code();
    result?;
    if output.restored != 0
        || output.code_prompts != 1
        || output.displayed != 1
        || !terminal.alive
        || current.is_some()
    {
        return Err(invalid(
            "Direct driver did not transfer its initial displayed session.",
        ));
    }
    let result = serde_json::json!({
        "schema_version": 1,
        "kind": "direct_driver_result",
        "scenario": config.scenario,
        "passed": true,
        "code_prompts": output.code_prompts,
        "displayed": output.displayed,
        "outcome": "transferred"
    });
    writeln!(output, "{result}")?;
    output.flush()
}

fn fixture_connection(
    config: &Config,
    terminal: &mut Terminal,
) -> io::Result<crate::owner_client::Connection> {
    crate::owner_client::Connection::connect_for_test(
        &config.owner_socket,
        config.owner,
        &mut || terminal.check(),
    )
}

/// Drives the interface's own-window join to the hand-off while the discovery watch is polled
/// on its own connection, as the interface's worker does. The code is typed at the prompt
/// `rdx join` prints, which is what the coordinator's PTY answers.
fn hand_off_beside_watch(
    viewer: &mut crate::installed_viewer::DirectViewer,
    watch: &mut InstalledDiscovery,
    terminal: &mut Terminal,
    output: &mut impl Write,
) -> io::Result<()> {
    use crate::installed_viewer::DirectEvent;
    let deadline = Instant::now() + Duration::from_secs(75);
    let mut is_reading_code = false;
    loop {
        terminal.check()?;
        if Instant::now() >= deadline {
            return Err(invalid("Interface direct driver exceeded its deadline."));
        }
        watch.poll()?;
        if is_reading_code {
            if let Some(code) = terminal.poll_code()? {
                viewer.supply_code(code)?;
                is_reading_code = false;
            }
        }
        match viewer.poll()? {
            Some(DirectEvent::NeedCode { .. }) => {
                terminal.begin_code()?;
                writeln!(output, "Type the eight-character code shown by the host:")?;
                output.flush()?;
                is_reading_code = true;
            }
            Some(DirectEvent::HandedOff) => {
                writeln!(output, "{}", messages::HANDED_OFF)?;
                return output.flush();
            }
            // What the owner says on the way to the hand-off; the interface only shows it.
            Some(
                DirectEvent::Opened
                | DirectEvent::Bound
                | DirectEvent::Phase(_)
                | DirectEvent::Releasing,
            )
            | None => {}
            Some(_) => return Err(invalid("Interface direct join did not hand off.")),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The watch outlives the hand-off: it is polled past its one-second renewal, so a watch the
/// owner had closed for the Direct open, or with the handed-off connection, fails here.
fn watch_still_answers(watch: &mut InstalledDiscovery, terminal: &mut Terminal) -> io::Result<()> {
    let until = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < until {
        terminal.check()?;
        watch.poll()?;
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// The owner refuses a Direct open on a connection that holds a discovery watch, so the
/// interface sends it on a second connection to the same owner and keeps the watch polled.
/// Only a real owner can show that it accepts that, and that the watch survives the hand-off.
#[test]
#[ignore = "requires coordinator-owned PTY and private RDX_MANAGED_DRIVER_CONFIG"]
fn direct_viewer_beside_discovery_driver() -> io::Result<()> {
    use crate::installed_viewer::{DirectTarget, DirectViewer};
    let config = Config::read()?;
    let is_selected = matches!(config.scenario, Scenario::DirectRecovery)
        && config.direct_driver == DirectDriver::Interface;
    if !is_selected || unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return Err(invalid(
            "Interface direct driver requires direct_recovery, its driver choice and a PTY.",
        ));
    }
    let mut terminal = Terminal::capture(None)?;
    let watching = fixture_connection(&config, &mut terminal)?;
    let mut watch = InstalledDiscovery::watch_on(watching, None, &mut || terminal.check())?;
    let route = config
        .route
        .parse()
        .map_err(|_| invalid("Invalid fixture route."))?;
    let target = DirectTarget::LanAddress { route, saved: None };
    let joining = fixture_connection(&config, &mut terminal)?;
    let mut viewer =
        DirectViewer::open(joining, target, false, None, None, &mut || terminal.check())?;
    let mut output = ObservedOutput {
        output: io::stdout().lock(),
        line: Vec::new(),
        restored: 0,
        code_prompts: 0,
        displayed: 0,
    };
    let result = hand_off_beside_watch(&mut viewer, &mut watch, &mut terminal, &mut output);
    terminal.end_code();
    result?;
    watch_still_answers(&mut watch, &mut terminal)?;
    if output.code_prompts != 1 || output.displayed != 1 || !terminal.alive {
        return Err(invalid(
            "Interface direct driver did not transfer its displayed session.",
        ));
    }
    let result = serde_json::json!({
        "schema_version": 1,
        "kind": "direct_driver_result",
        "scenario": config.scenario,
        "direct_driver": "interface",
        "passed": true,
        "code_prompts": output.code_prompts,
        "displayed": output.displayed,
        "outcome": "transferred"
    });
    writeln!(output, "{result}")?;
    output.flush()
}
