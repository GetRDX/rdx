//! The Host tab's keys as they apply to the host right now. The tab's list of keys and the
//! key hints are both drawn from `host_actions`, so neither offers a key that the interface
//! would turn away or that has nothing to act on. A key that is not offered still answers as
//! it always did when pressed.
use super::foreground::{self, CAN_START, STARTUP_ADOPTS_OWN_HOST};
use super::host_code;
use super::host_status::{HostMode, HostStatus};
use super::overlays::BUSY_NOTICE;
use super::state::{Foreground, State};
use super::tailscale_qr;

/// Only a Windows build that can host has the firewall command.
const HAS_FIREWALL_KEY: bool = cfg!(all(target_os = "windows", feature = "windows-host-catalog"));
/// Only macOS has `rdx host reset`.
const HAS_RESET_KEY: bool = cfg!(target_os = "macos");
/// Only Windows has `rdx host --daemon --elevated`.
const HAS_ELEVATED_KEY: bool = cfg!(target_os = "windows");
/// A host whose owner could not be read is asked again at the next read. A Windows build
/// without a host catalog never learns the owner, so there the line would never come true.
const READS_OWNER: bool = cfg!(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
));
const READING_OWNER: &str = "Reading the host's state…";

/// A key, what the Host tab says it does, and the shorter words of the key hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostAction {
    pub key: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
}

const fn action(key: &'static str, label: &'static str, hint: &'static str) -> HostAction {
    HostAction { key, label, hint }
}

const HOST_HERE: HostAction = action("h", "host from this interface until it closes", "host here");
const START: HostAction = action("s", "start hosting in the background", "start");
// The hint is as short as it can be: with it, the six keys of a host started here fit one
// row of the smallest window, and a second row would take the one that says who may join.
const MOVE: HostAction = action("s", "move hosting to the background", "background");
const STOP: HostAction = action("x", "stop hosting", "stop");
const STARTUP: HostAction = action("d", "host at every sign-in", "startup");
const NO_STARTUP: HostAction = action("D", "remove sign-in startup", "no startup");
const RESET: HostAction = action("R", "clear an interrupted startup removal", "reset");
const ELEVATED: HostAction = action(
    "E",
    "host at every sign-in with administrator rights",
    "admin",
);
const FIREWALL: HostAction = action(
    "a",
    "add the firewall rules now (hosting adds them too)",
    "firewall",
);
const LAN: HostAction = action("L", "turn LAN hosting on or off", "LAN");
const CODE: HostAction = action("c", "show a pairing code", "code");
const HOST_QR: HostAction = action("c", "show the QR code to join over Tailscale", "QR");
const ACCESS: HostAction = action("t", "show who may connect over Tailscale", "access");

/// The keys that apply now, the most pressing first (a narrow hint bar keeps the first ones),
/// and a line that says why others are
/// missing where the rest of the tab does not already say it.
#[derive(Debug, PartialEq, Eq)]
pub struct HostActions {
    pub keys: Vec<HostAction>,
    pub reason: Option<&'static str>,
}

/// Who hosts, as far as the keys are concerned. A host this interface started is told by the
/// interface's own record, whatever the last read of the host said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    OwnStarting,
    OwnHosting,
    /// A background start is taking over the host this interface runs.
    HandingOver,
    OwnStopping,
    Checking,
    Unreachable,
    NotHosting,
    Background,
    Terminal,
    Stopping,
    /// A host runs and who keeps it alive is not known.
    Unowned,
}

fn phase(state: &State) -> Phase {
    match state.foreground {
        Foreground::Starting { .. } => Phase::OwnStarting,
        Foreground::Stopping { .. } => Phase::OwnStopping,
        Foreground::Hosting { .. } if foreground::is_handing_over(state) => Phase::HandingOver,
        Foreground::Hosting { .. } => Phase::OwnHosting,
        Foreground::Idle => phase_of(&state.host),
    }
}

fn phase_of(status: &HostStatus) -> Phase {
    let mode = match status {
        HostStatus::Checking => return Phase::Checking,
        HostStatus::NotHosting => return Phase::NotHosting,
        HostStatus::Unreachable(_) => return Phase::Unreachable,
        HostStatus::Hosting(info) => info.mode,
    };
    match mode {
        HostMode::Native => Phase::Background,
        HostMode::Terminal => Phase::Terminal,
        HostMode::Stopping => Phase::Stopping,
        // Only the interface's own record says that a host is its own.
        HostMode::Unknown | HostMode::Interface => Phase::Unowned,
    }
}

/// The one place that says which Host tab keys apply. Every command but a stop of the
/// interface's own host, and a code of that host, waits for the command that is running.
/// The card about access over Tailscale is no command: it opens whatever the host does.
pub fn host_actions(state: &State) -> HostActions {
    let phase = phase(state);
    let is_free = state.running.is_none();
    let mut keys = Vec::new();
    keys.extend(stop(phase, is_free));
    if tailscale_qr::can_request(state) {
        keys.push(HOST_QR);
    } else if host_code::can_request(state) {
        keys.push(CODE);
    }
    if is_free {
        keys.extend(starts(phase, foreground::can_move(state)));
        keys.extend(startup(phase));
        keys.extend(settings(phase, state.has_read_lan_hosting));
    }
    keys.push(ACCESS);
    if is_free {
        keys.extend(startup_variants(phase));
    }
    let reason = reason(phase, is_free);
    HostActions { keys, reason }
}

/// A host is started only where a read found none. The interface's own host can be handed
/// to the background where a background start adopts it and its lease can move (`can_move`).
fn starts(phase: Phase, can_move: bool) -> Vec<HostAction> {
    match phase {
        Phase::NotHosting if CAN_START => vec![HOST_HERE, START],
        Phase::NotHosting => vec![START],
        Phase::OwnHosting if can_move => vec![MOVE],
        _ => Vec::new(),
    }
}

/// The interface's own host is stopped through its lease, beside any command. A host that is
/// being handed over or is already stopping is not asked again.
fn stop(phase: Phase, is_free: bool) -> Option<HostAction> {
    match phase {
        Phase::OwnStarting | Phase::OwnHosting => Some(STOP),
        Phase::Background | Phase::Terminal | Phase::Unowned if is_free => Some(STOP),
        _ => None,
    }
}

/// Whether sign-in startup is registered is not known here, so both keys stand wherever
/// either could be meant.
fn startup(phase: Phase) -> Vec<HostAction> {
    match phase {
        Phase::NotHosting | Phase::Background | Phase::Unowned => vec![STARTUP, NO_STARTUP],
        Phase::OwnHosting if STARTUP_ADOPTS_OWN_HOST => vec![STARTUP],
        _ => Vec::new(),
    }
}

/// The keys of the two startup commands that only one platform has: recovering a removal
/// that was interrupted (macOS) and starting with administrator rights (Windows). A removal
/// stops hosting first, so what an interrupted one leaves is a computer that is not hosting,
/// and that is where both are offered. They come last, and a running host's keys have to fit
/// one row of the smallest window without them. Pressed anywhere else they act as before.
fn startup_variants(phase: Phase) -> Vec<HostAction> {
    if phase != Phase::NotHosting {
        return Vec::new();
    }
    let mut keys = Vec::new();
    keys.extend(HAS_RESET_KEY.then_some(RESET));
    keys.extend(HAS_ELEVATED_KEY.then_some(ELEVATED));
    keys
}

/// The firewall rule, where a start or a running host uses it, and the LAN hosting setting,
/// which the next start reads and every host that runs may follow, whoever keeps it alive.
fn settings(phase: Phase, has_read_lan_hosting: bool) -> Vec<HostAction> {
    let is_settled = matches!(
        phase,
        Phase::NotHosting | Phase::Background | Phase::OwnHosting
    );
    let is_hosted_elsewhere = matches!(phase, Phase::Terminal | Phase::Unowned);
    let mut keys = Vec::new();
    if is_settled && HAS_FIREWALL_KEY {
        keys.push(FIREWALL);
    }
    if (is_settled || is_hosted_elsewhere) && has_read_lan_hosting {
        keys.push(LAN);
    }
    keys
}

/// Why keys are missing, in the words the keys themselves answer with. None where the tab
/// already says it: its first line while it checks or cannot read the host, and the line
/// about the host started here while that host starts or stops.
fn reason(phase: Phase, is_free: bool) -> Option<&'static str> {
    match phase {
        Phase::HandingOver => Some(foreground::MOVING_TO_BACKGROUND),
        Phase::Stopping => host_code::refusal(HostMode::Stopping),
        Phase::Terminal => host_code::refusal(HostMode::Terminal),
        Phase::Unowned if READS_OWNER => Some(READING_OWNER),
        _ if !is_free => Some(BUSY_NOTICE),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{init, update, Effect, Msg};
    use crate::tui::host_status::HostInfo;
    use crate::tui::model::Tone;
    use crate::tui::state::{Overlay, Reload, RunningCommand, Tab};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Size;
    use rdx_control::{HostEndpoint, HostSnapshot, HostTransport, PairingAvailability};
    use std::time::Instant;

    const INSTANCE: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
    const ALL_KEYS: &str = "hsxdDaLctRE";
    /// Which column of a case this build reads: macOS, Windows with a host catalog, Windows
    /// without one, Linux.
    const BUILD: usize = if cfg!(target_os = "macos") {
        0
    } else if cfg!(target_os = "linux") {
        3
    } else if cfg!(feature = "windows-host-catalog") {
        1
    } else {
        2
    };
    /// Keys this build does not bind on the Host tab; they answer nothing.
    const UNBOUND: &str = ["aE", "R", "acR", "aRE"][BUILD];
    /// A case that cannot come up in this build.
    const NEVER: (&str, &str) = ("-", "-");

    #[derive(Clone, Copy)]
    enum Read {
        Checking,
        NotHosting,
        Unreachable,
        Mode(HostMode),
        /// A background host with no address on this network, so it has no code to give.
        BackgroundWithoutLan,
    }

    #[derive(Clone, Copy)]
    enum Running {
        Nothing,
        Command(&'static str),
    }

    struct Case {
        name: &'static str,
        foreground: Foreground,
        read: Read,
        running: Running,
        change: fn(&mut State),
        /// For each build: the keys offered, in order, then the keys that are not offered
        /// although pressing them still does something.
        expected: [(&'static str, &'static str); 4],
    }

    fn host(mode: HostMode, has_lan: bool) -> HostStatus {
        let lan = HostEndpoint {
            transport: HostTransport::Lan,
            address: "192.0.2.20:49379".parse().unwrap(),
        };
        let snapshot = HostSnapshot {
            pairing: PairingAvailability::Closed,
            listener: "listening".into(),
            endpoints: has_lan.then_some(lan).into_iter().collect(),
            ..HostSnapshot::default()
        };
        HostStatus::Hosting(Box::new(HostInfo::with_mode(INSTANCE, &snapshot, mode)))
    }

    fn build(case: &Case) -> State {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        state.tab = Tab::Host;
        state.has_read_lan_hosting = true;
        state.lan_hosting = Some(true);
        state.foreground = case.foreground;
        // As the worker reports a lease where nothing keeps the host from moving.
        state.own_host_moves = foreground::CAN_MOVE_TO_BACKGROUND;
        state.host = match case.read {
            Read::Checking => HostStatus::Checking,
            Read::NotHosting => HostStatus::NotHosting,
            Read::Unreachable => HostStatus::Unreachable("timed out".into()),
            Read::Mode(mode) => host(mode, true),
            Read::BackgroundWithoutLan => host(HostMode::Native, false),
        };
        if let Running::Command(label) = case.running {
            state.running = Some(RunningCommand {
                label: label.into(),
                reload: Reload::Host,
            });
        }
        (case.change)(&mut state);
        state
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Answer {
        /// Something was started, also when a card asked first.
        Acts,
        /// Turned away with a notice that says why.
        Refused,
        /// Nothing at all.
        Silent,
    }

    fn key(state: &mut State, key: char) -> Vec<Effect> {
        let key = KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE);
        let at = state.now;
        update(state, Msg::Key { key, at })
    }

    /// What the interface itself does with the key, the question it asks first answered yes.
    fn press(case: &Case, pressed: char) -> Answer {
        let mut state = build(case);
        let mut effects = key(&mut state, pressed);
        if matches!(state.overlay, Some(Overlay::Confirm(_))) {
            // A question that ends a session takes no key until it could be read.
            state.now += crate::tui::state::ANSWER_GUARD;
            effects.extend(key(&mut state, 'y'));
        }
        let was_warned = state
            .notice
            .as_ref()
            .is_some_and(|notice| notice.tone == Tone::Warn);
        match (effects.is_empty(), was_warned) {
            (false, _) => Answer::Acts,
            (true, true) => Answer::Refused,
            (true, false) => Answer::Silent,
        }
    }

    const IDLE: Foreground = Foreground::Idle;
    const STARTING: Foreground = Foreground::Starting { run: 1 };
    const HOSTING: Foreground = Foreground::Hosting { run: 1 };
    const STOPPING: Foreground = Foreground::Stopping { run: 1 };
    const FREE: Running = Running::Nothing;
    const BUSY: Running = Running::Command("host lan on");

    fn unchanged(_: &mut State) {}

    fn case(
        name: &'static str,
        (foreground, read, running): (Foreground, Read, Running),
        expected: [(&'static str, &'static str); 4],
    ) -> Case {
        Case {
            name,
            foreground,
            read,
            running,
            change: unchanged,
            expected,
        }
    }

    fn cases() -> Vec<Case> {
        let groups = [
            no_host_cases(),
            background_cases(),
            other_host_cases(),
            own_host_cases(),
            changed_cases(),
        ];
        groups.into_iter().flatten().collect()
    }

    fn no_host_cases() -> Vec<Case> {
        vec![
            case(
                "not hosting",
                (IDLE, Read::NotHosting, FREE),
                [
                    ("hsdDLtR", "x"),
                    ("hsdDaLtE", "x"),
                    ("sdDLtE", "x"),
                    ("hsdDLt", "x"),
                ],
            ),
            case(
                "not hosting, a command runs",
                (IDLE, Read::NotHosting, BUSY),
                [("t", ""), ("t", ""), ("t", ""), ("t", "")],
            ),
            case(
                "checking",
                (IDLE, Read::Checking, FREE),
                [
                    ("t", "sxdDRL"),
                    ("t", "sxdDEaL"),
                    ("t", "sxdDEL"),
                    ("t", "sxdDL"),
                ],
            ),
            case(
                "unreachable",
                (IDLE, Read::Unreachable, FREE),
                [
                    ("t", "sxdDRL"),
                    ("t", "sxdDEaL"),
                    ("t", "sxdDEL"),
                    ("t", "sxdDL"),
                ],
            ),
        ]
    }

    fn background_cases() -> Vec<Case> {
        let background = Read::Mode(HostMode::Native);
        vec![
            case(
                "background",
                (IDLE, background, FREE),
                [
                    ("xcdDLt", "hsR"),
                    ("xdDaLt", "sE"),
                    ("xdDLt", "sE"),
                    ("xcdDLt", "s"),
                ],
            ),
            case(
                "background, a command runs",
                (IDLE, background, BUSY),
                [("t", ""), ("t", ""), ("t", ""), ("t", "")],
            ),
            case(
                "background without a LAN address",
                (IDLE, Read::BackgroundWithoutLan, FREE),
                [
                    ("xdDLt", "sR"),
                    ("xdDaLt", "sE"),
                    ("xdDLt", "sE"),
                    ("xdDLt", "s"),
                ],
            ),
        ]
    }

    fn other_host_cases() -> Vec<Case> {
        use HostMode::{Stopping, Terminal, Unknown};
        vec![
            case(
                "another terminal",
                (IDLE, Read::Mode(Terminal), FREE),
                [
                    ("xLt", "sdDR"),
                    ("xLt", "sdDEa"),
                    ("xLt", "sdDE"),
                    ("xLt", "sdD"),
                ],
            ),
            case(
                "stopping",
                (IDLE, Read::Mode(Stopping), FREE),
                [
                    ("t", "sxdDRL"),
                    ("t", "sxdDEaL"),
                    ("t", "sxdDEL"),
                    ("t", "sxdDL"),
                ],
            ),
            case(
                "owner not readable",
                (IDLE, Read::Mode(Unknown), FREE),
                [
                    ("xdDLt", "sR"),
                    ("xdDLt", "saE"),
                    ("xdDLt", "sE"),
                    ("xdDLt", "s"),
                ],
            ),
        ]
    }

    /// The host can answer as the interface's own before it holds its lease, and while it stops.
    /// While a Windows host starts it adds its firewall rules itself, and until its stop ends a
    /// start that was ended may not yet have left its request with Windows for the next change
    /// to wait for, so `a` is turned away in both.
    fn own_host_cases() -> Vec<Case> {
        let own = Read::Mode(HostMode::Interface);
        let handing_over = Running::Command("host detach");
        vec![
            case(
                "own, starting",
                (STARTING, own, FREE),
                [("xt", "DR"), ("xt", ""), NEVER, ("xt", "")],
            ),
            case(
                "own, hosting",
                (HOSTING, own, FREE),
                [("xcsdLt", "DR"), ("xcsaLt", ""), NEVER, ("xcLt", "")],
            ),
            case(
                "own, hosting, a command runs",
                (HOSTING, own, BUSY),
                [("xct", ""), ("xct", ""), NEVER, ("xct", "")],
            ),
            case(
                "own, being handed over",
                (HOSTING, own, handing_over),
                [("ct", ""), NEVER, NEVER, NEVER],
            ),
            case(
                "own, stopping",
                (STOPPING, own, FREE),
                [("t", "DRL"), ("t", "L"), NEVER, ("t", "L")],
            ),
        ]
    }

    /// Cases that need more of the state than who hosts and whether a command runs.
    fn changed_cases() -> Vec<Case> {
        let own = (HOSTING, Read::Mode(HostMode::Interface), FREE);
        vec![
            Case {
                change: |state| state.has_read_lan_hosting = false,
                ..case(
                    "not hosting, the LAN setting not read yet",
                    (IDLE, Read::NotHosting, FREE),
                    [
                        ("hsdDtR", "x"),
                        ("hsdDatE", "x"),
                        ("sdDtE", "x"),
                        ("hsdDt", "x"),
                    ],
                )
            },
            Case {
                change: |state| state.own_code.is_in_flight = true,
                ..case(
                    "own, a code is on its way",
                    own,
                    [("xsdLt", "DR"), ("xsaLt", ""), NEVER, ("xLt", "")],
                )
            },
            Case {
                change: |state| state.is_transfer_pending = true,
                ..case(
                    "own, handed over and not yet told so",
                    own,
                    [("ct", "sdDRL"), NEVER, NEVER, NEVER],
                )
            },
        ]
    }

    fn offered(case: &Case) -> String {
        let actions = host_actions(&build(case));
        actions.keys.iter().map(|action| action.key).collect()
    }

    #[test]
    fn each_state_offers_the_keys_that_apply_and_no_other() {
        for case in cases() {
            let (expected, _) = case.expected[BUILD];
            if expected != NEVER.0 {
                assert_eq!(offered(&case), expected, "{}", case.name);
            }
        }
    }

    /// The interface's own answer to each key is the measure: an offered key is acted on, a
    /// key that is left out is turned away with its reason, and the few that are left out
    /// although they would still run are named by the case.
    #[test]
    fn an_offered_key_is_never_refused_and_a_withheld_key_answers_as_before() {
        for case in cases() {
            let (_, still_acts) = case.expected[BUILD];
            if still_acts == NEVER.1 {
                continue;
            }
            let offered = offered(&case);
            // A stop that was already asked for is not asked again, and says nothing.
            let is_stop_repeated = |key| key == 'x' && case.foreground == STOPPING;
            for key in ALL_KEYS.chars() {
                let expected = if offered.contains(key) || still_acts.contains(key) {
                    Answer::Acts
                } else if UNBOUND.contains(key) || is_stop_repeated(key) {
                    Answer::Silent
                } else {
                    Answer::Refused
                };
                assert_eq!(press(&case, key), expected, "{}: {key}", case.name);
            }
        }
    }
}
