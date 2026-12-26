//! Windows Defender Firewall for the Windows host.
//!
//! Before a host listens, [`admit_before_listening`] reads the policy for the exact program it
//! is about to run and, when a network the host serves lacks RDX's rule or is blocked only by a
//! rule Windows added from its own prompt, makes exactly that change: directly when this process
//! is already elevated, after Windows' UAC prompt otherwise. RDX asks no question of its own and
//! hosting continues whatever the outcome. After the host listens, [`guidance`] says what other
//! devices still cannot reach. `rdx host allow-firewall` ([`allow`]) makes the same change on
//! request, and also turns RDX's own rules back on.
//!
//! RDX's rules have fixed names derived from the program path ([`rule_names`]), so the same
//! path always has the same rules: interactive hosting runs from one fixed directory per
//! channel, so they are added once per machine.

use rdx_win_desktop::firewall::{
    self, Elevation, Inbound, Mode, Network, Plan, PortFacts, ProgramChanges, Protocol, Route,
    RuleName, RuleNames, RuleProgram, RuleProgramError, State,
};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
    thread::{self, JoinHandle},
    time::Duration,
};

/// How long the change may run once PowerShell has started; consent has no limit.
const ELEVATION_LIMIT: Duration = Duration::from_secs(120);
const CANCEL_POLL: Duration = Duration::from_millis(100);

const NO_DESKTOP: &str = "Windows cannot ask for administrator approval in this session (it has no desktop), so RDX did not change Windows Defender Firewall. A start from a desktop session asks.";
const EARLIER_AWAITS_APPROVAL: &str = "An earlier Windows Defender Firewall change is still waiting for administrator approval. Waiting for it before asking again.";
/// An elevated process asks no one: its earlier change is simply still running.
const EARLIER_RUNNING: &str =
    "An earlier Windows Defender Firewall change is still running. Waiting for it first.";

/// A change that has started, with the route it took.
struct Pending {
    worker: JoinHandle<Elevation>,
    route: Route,
}

impl Pending {
    /// The line for a later change that has to wait for this one.
    fn waiting_line(&self) -> &'static str {
        match self.route {
            Route::Uac => EARLIER_AWAITS_APPROVAL,
            Route::Elevated | Route::NoDesktop => EARLIER_RUNNING,
        }
    }
}

/// A change whose wait was ended (by `x` or a quit in the full-screen interface, which keeps
/// running after a cancelled start) while Windows' consent prompt may still be up, or while an
/// elevated PowerShell still runs it. Ending the wait cannot withdraw that request, and an
/// approval given later still makes the change, so the next change waits for it instead of
/// raising a second request beside it.
static EARLIER: Mutex<Option<Pending>> = Mutex::new(None);

fn earlier() -> MutexGuard<'static, Option<Pending>> {
    EARLIER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// RDX's rules for the host at `program` on `channel`. The names carry the first 12 hex digits
/// of the SHA-256 of the lowercased plain path, so they are the same for every version run from
/// that path and differ for any other path.
pub(crate) fn rule_names(program: &RuleProgram, channel: &str) -> RuleNames {
    let digest = Sha256::digest(program.as_str().to_lowercase().as_bytes());
    let tag: String = digest[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let rule = |protocol: &str, slot: &str, networks: &str| RuleName {
        name: format!("RDX-{channel}-host-{protocol}-{tag}-{slot}"),
        display: format!("RDX host ({channel}) {protocol} {tag} {networks}"),
    };
    RuleNames {
        tcp_private: rule("TCP", "private", "private networks"),
        tcp_domain: rule("TCP", "domain", "domain networks"),
        tcp_tailscale: rule("TCP", "tailscale", "Tailscale"),
        udp_private: rule("UDP", "private", "private networks"),
        udp_domain: rule("UDP", "domain", "domain networks"),
        udp_tailscale: rule("UDP", "tailscale", "Tailscale"),
    }
}

/// The host program as a firewall rule names it: the plain form of its canonical path.
fn rule_program(host: &Path) -> Result<RuleProgram, RuleProgramError> {
    host.to_str()
        .ok_or(RuleProgramError::NotPlain)
        .and_then(RuleProgram::new)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HostInbound {
    pub tcp: Inbound,
    pub udp: Inbound,
    pub lan_profiles: u32,
}

impl HostInbound {
    pub(crate) fn is_public_network(&self) -> bool {
        self.tcp.lan == State::PublicNetwork || self.udp.lan == State::PublicNetwork
    }

    fn is_admitted(&self) -> bool {
        self.tcp.lan == State::Admitted
            && self.tcp.tailscale == State::Admitted
            && self.udp.lan == State::Admitted
            && self.udp.tailscale == State::Admitted
    }

    fn summary_state(&self) -> &'static str {
        let all = [
            self.tcp.lan,
            self.tcp.tailscale,
            self.udp.lan,
            self.udp.tailscale,
        ];
        if self.is_public_network() {
            "public network"
        } else if all.contains(&State::Shielded) {
            "shielded"
        } else if all.contains(&State::Blocked) || all.contains(&State::PromptBlocked) {
            "blocked"
        } else if all.contains(&State::TurnedOff) {
            "turned off"
        } else if all.contains(&State::NoRule) {
            "missing"
        } else if all.contains(&State::Unconfirmed) {
            "unconfirmed"
        } else {
            "admitted"
        }
    }
}

fn host_inbound(read: &PortFacts) -> HostInbound {
    HostInbound {
        tcp: read.states(Protocol::Tcp),
        udp: read.states(Protocol::Udp),
        lan_profiles: read.lan_profiles(),
    }
}

/// Reads the policy for the host at `host`, with the states of RDX's rules for that path.
fn read(host: &Path) -> Option<PortFacts> {
    let names = rule_program(host)
        .ok()
        .map(|program| rule_names(&program, rdx_control::CHANNEL));
    firewall::inspect(host, rdx_control::PUBLIC_PORT, names.as_ref())
}

pub(crate) fn inspect(host: &Path) -> Option<HostInbound> {
    read(host).map(|read| host_inbound(&read))
}

/// What a guidance line adds about the next start after a missing rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Again {
    /// Not elevated: the next start asks for administrator approval again.
    Asks,
    /// Already elevated: the next start makes the change again, without asking.
    Tries,
    /// Session 0, or the explicit command reporting what it left.
    Nothing,
    /// The end of `rdx host --daemon`: sign-in starts never ask.
    SignIn,
}

impl Again {
    fn of(route: Route) -> Self {
        match route {
            Route::Elevated => Self::Tries,
            Route::Uac => Self::Asks,
            Route::NoDesktop => Self::Nothing,
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Asks => " The next start asks again.",
            Self::Tries => " The next start tries again.",
            Self::Nothing => "",
            Self::SignIn => " Sign-in starts do not ask for administrator approval.",
        }
    }
}

fn network_names(lan: bool, tailscale: bool, lan_profiles: u32) -> Option<&'static str> {
    let domain_only = (lan_profiles & (firewall::PROFILE_DOMAIN | firewall::PROFILE_PRIVATE))
        == firewall::PROFILE_DOMAIN;
    match (lan, tailscale, domain_only) {
        (true, true, true) => Some("the domain network and Tailscale"),
        (true, false, true) => Some("the domain network"),
        (true, true, false) => Some("the private LAN and Tailscale"),
        (true, false, false) => Some("the private LAN"),
        (false, true, _) => Some("Tailscale"),
        (false, false, _) => None,
    }
}

const REPORTED: [State; 7] = [
    State::PublicNetwork,
    State::Shielded,
    State::Blocked,
    State::PromptBlocked,
    State::TurnedOff,
    State::NoRule,
    State::Unconfirmed,
];

fn tcp_line(state: State, networks: &str, again: &str) -> Option<String> {
    Some(match state {
        State::PublicNetwork => rdx_words::FIREWALL_PUBLIC_NETWORK.to_owned(),
        State::Shielded => format!("Windows Defender Firewall blocks all incoming connections on {networks}, so other devices there cannot connect. RDX does not change that setting."),
        State::Blocked => format!("Windows Defender Firewall has a block rule for this host on {networks}, so other devices there cannot connect. RDX leaves that rule in place."),
        State::PromptBlocked => format!("Windows Defender Firewall blocks this host on {networks} with a rule Windows added from its own prompt, so other devices there cannot connect.{again}"),
        State::TurnedOff => format!("The Windows Defender Firewall rule for this host on {networks} is turned off, so other devices there cannot connect. RDX leaves it off."),
        State::NoRule => format!("Windows Defender Firewall has no inbound rule for this host on {networks}, so other devices there cannot connect.{again}"),
        State::Unconfirmed => format!("Windows Defender Firewall does not show that this host is admitted on {networks}, so other devices there may be unable to connect."),
        State::Admitted => return None,
    })
}

fn udp_line(state: State, networks: &str, again: &str) -> Option<String> {
    const EFFECT: &str = "video and desktop connections there cannot start";
    Some(match state {
        State::PublicNetwork => rdx_words::FIREWALL_PUBLIC_NETWORK_UDP.to_owned(),
        State::PromptBlocked => format!("Windows Defender Firewall blocks this host's UDP traffic on {networks} with a rule Windows added from its own prompt, so {EFFECT}.{again}"),
        State::Blocked => format!("Windows Defender Firewall has a UDP block rule for this host on {networks}, so {EFFECT}. RDX leaves that rule in place."),
        State::TurnedOff => format!("The Windows Defender Firewall UDP rule for this host on {networks} is turned off, so {EFFECT}. RDX leaves it off."),
        State::NoRule => format!("Windows Defender Firewall has no inbound UDP rule for this host on {networks}, so {EFFECT}.{again}"),
        State::Unconfirmed => format!("Windows Defender Firewall does not show that this host's UDP traffic is admitted on {networks}, so video and desktop connections there may not start."),
        State::Shielded | State::Admitted => return None,
    })
}

fn guidance_for(inbound: &HostInbound, again: Again) -> Option<String> {
    let again = again.text();
    let mut lines = Vec::new();
    for state in REPORTED {
        let networks = network_names(
            inbound.tcp.lan == state,
            inbound.tcp.tailscale == state,
            inbound.lan_profiles,
        );
        lines.extend(networks.and_then(|networks| tcp_line(state, networks, again)));
    }
    let tcp = &inbound.tcp;
    let udp = &inbound.udp;
    for state in REPORTED {
        let networks = network_names(
            udp.lan == state && tcp.lan == State::Admitted,
            udp.tailscale == state && tcp.tailscale == State::Admitted,
            inbound.lan_profiles,
        );
        lines.extend(networks.and_then(|networks| udp_line(state, networks, again)));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Guidance to print once a host listens, or `None` when every network the host serves admits
/// it (or the firewall does not apply there).
pub(crate) fn guidance(inbound: &HostInbound) -> Option<String> {
    guidance_for(inbound, Again::of(firewall::route()))
}

/// Guidance at the end of `rdx host --daemon`, about the sign-in host.
pub(crate) fn startup_guidance(inbound: &HostInbound) -> Option<String> {
    guidance_for(inbound, Again::SignIn)
}

/// The changes a request line names, in order.
fn change_list(plan: &Plan) -> String {
    let changes: Vec<&str> = [
        (plan.adds(), "adding inbound rules for rdx-host.exe"),
        (plan.enables(), "turning RDX's rules back on"),
        (
            !plan.removals.is_empty(),
            "removing the block rules Windows added for it from its own prompt",
        ),
    ]
    .into_iter()
    .filter_map(|(planned, change)| planned.then_some(change))
    .collect();
    match changes.split_last() {
        Some((last, [])) => (*last).to_owned(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// The line printed just before the change runs (and before Windows' prompt, if any).
fn request_line(plan: &Plan, route: Route, lan_profiles: u32) -> String {
    let networks = network_names(plan.lan, plan.tailscale, lan_profiles).unwrap_or("its networks");
    let approval = if route == Route::Uac {
        " Windows may ask for administrator approval."
    } else {
        ""
    };
    format!(
        "Updating Windows Defender Firewall so other devices on {networks} can connect to this host: {}.{approval}",
        change_list(plan)
    )
}

fn success_line(lan: bool, tailscale: bool, lan_profiles: u32) -> Option<String> {
    network_names(lan, tailscale, lan_profiles)
        .map(|networks| format!("Windows Defender Firewall now admits this host on {networks}."))
}

/// The line for a change that did not succeed. A decline prints nothing at once: the line after
/// the banner says what other devices cannot reach.
fn failure_text(outcome: Elevation) -> Option<String> {
    match outcome {
        Elevation::Exited(0) | Elevation::Declined => None,
        Elevation::Exited(code) => Some(format!(
            "The Windows Defender Firewall change failed (PowerShell exit {code})."
        )),
        Elevation::TimedOut => {
            Some("The Windows Defender Firewall change did not finish within 2 minutes.".into())
        }
        Elevation::Failed => Some("The Windows Defender Firewall change could not start.".into()),
        Elevation::Unknown => Some(
            "The Windows Defender Firewall change started, but its result could not be read."
                .into(),
        ),
    }
}

/// Runs `script` on `route`, checking `check` every 100 ms: no limit applies while Windows'
/// consent prompt is up, and Ctrl+C or a closed console still ends the wait. A late approval
/// makes only the planned change.
fn run(
    script: &str,
    route: Route,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<Elevation> {
    let worker =
        firewall::start_powershell(&firewall::encode_command(script), ELEVATION_LIMIT, route);
    wait(Pending { worker, route }, check)
}

/// Waits for `pending`, checking `check` every 100 ms. A wait that `check` ends leaves the
/// change for the next one to wait for.
fn wait(pending: Pending, check: &mut impl FnMut() -> io::Result<()>) -> io::Result<Elevation> {
    while !pending.worker.is_finished() {
        if let Err(error) = check() {
            *earlier() = Some(pending);
            return Err(error);
        }
        thread::sleep(CANCEL_POLL);
    }
    Ok(pending.worker.join().unwrap_or(Elevation::Unknown))
}

/// Waits for a change whose earlier wait was ended, saying so while it is still running.
/// Nothing is read before it ends: its approval changes what a read shows.
fn settle_earlier(
    output: &mut impl Write,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let Some(pending) = earlier().take() else {
        return Ok(());
    };
    if !pending.worker.is_finished() {
        writeln!(output, "{}", pending.waiting_line())?;
        output.flush()?;
    }
    wait(pending, check).map(drop)
}

/// Networks of `plan` that a new read shows admitted for both protocols.
fn admitted(plan: &Plan, read: &PortFacts) -> (bool, bool) {
    let both = |network| {
        [Protocol::Tcp, Protocol::Udp]
            .into_iter()
            .all(|protocol| read.state(protocol, network) == State::Admitted)
    };
    (
        plan.lan && both(Network::Lan),
        plan.tailscale && both(Network::Tailscale),
    )
}

/// Before a Windows host at `host` listens: adds RDX's rules where a network the host serves
/// lacks them, and replaces the block rules Windows added from its own prompt, with no question
/// of RDX's own. `ask` is false for the background owner, whose launcher already did this.
/// Hosting continues whatever happens to the firewall, so the only errors are an output error
/// or a cancellation from `check`; no host has been started then.
pub(crate) fn admit_before_listening(
    host: &Path,
    ask: bool,
    output: &mut impl Write,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    if !ask {
        return Ok(());
    }
    settle_earlier(output, check)?;
    let before = read(host);
    // The read takes about a second and cannot be ended early. A stop asked for meanwhile ends
    // the start here, before anything is said or Windows is asked.
    check()?;
    // An unreadable policy is reported after the host listens.
    let Some(before) = before else {
        return Ok(());
    };
    let plan = before.plan(Mode::Automatic);
    if plan.is_empty() {
        return Ok(());
    }
    match rule_program(host) {
        Ok(program) => change(host, &plan, &program, before.lan_profiles(), output, check),
        Err(error) => writeln!(
            output,
            "The host path cannot be named in a Windows Defender Firewall rule: {error}."
        ),
    }
}

/// Makes the automatic change `plan` for the host at `host`, the line that says what changes
/// printed first, and says how it ended.
fn change(
    host: &Path,
    plan: &Plan,
    program: &RuleProgram,
    lan_profiles: u32,
    output: &mut impl Write,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let names = rule_names(program, rdx_control::CHANNEL);
    let route = firewall::route();
    if route == Route::NoDesktop {
        return writeln!(output, "{NO_DESKTOP}");
    }
    writeln!(output, "{}", request_line(plan, route, lan_profiles))?;
    output.flush()?;
    let script = firewall::change_script(&[ProgramChanges {
        plan,
        program,
        names: &names,
    }]);
    let line = match run(&script, route, check)? {
        Elevation::Exited(0) => {
            let after = firewall::inspect(host, rdx_control::PUBLIC_PORT, Some(&names));
            let (lan, tailscale) = after
                .as_ref()
                .map_or((false, false), |read| admitted(plan, read));
            let after_profiles = after.as_ref().map_or(lan_profiles, PortFacts::lan_profiles);
            success_line(lan, tailscale, after_profiles)
        }
        outcome => failure_text(outcome),
    };
    if let Some(line) = line {
        writeln!(output, "{line}")?;
    }
    output.flush()
}

/// One program `allow` admits.
struct Target {
    host: PathBuf,
    program: RuleProgram,
    names: RuleNames,
    plan: Plan,
    inbound: HostInbound,
    only_public_network_blocking: bool,
}

impl Target {
    fn read(host: PathBuf) -> io::Result<Self> {
        let program = rule_program(&host).map_err(|error| {
            io::Error::other(format!(
                "The host path cannot be named in a Windows Defender Firewall rule: {error}. No firewall rules changed."
            ))
        })?;
        let names = rule_names(&program, rdx_control::CHANNEL);
        let read = firewall::inspect(&host, rdx_control::PUBLIC_PORT, Some(&names)).ok_or_else(
            || {
                io::Error::other(
                    "Windows Defender Firewall settings could not be read. No firewall rules changed.",
                )
            },
        )?;
        Ok(Self {
            plan: read.plan(Mode::Explicit),
            inbound: host_inbound(&read),
            only_public_network_blocking: read.only_public_network_blocking(),
            host,
            program,
            names,
        })
    }
}

fn is_host_executable_name(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("rdx-host.exe"))
}

fn push_unique_host(hosts: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !is_host_executable_name(&candidate) {
        return;
    }
    let Ok(candidate_program) = rule_program(&candidate) else {
        return;
    };
    let candidate_folded = candidate_program.as_str().to_lowercase();
    let duplicate = hosts.iter().any(|host| {
        rule_program(host)
            .is_ok_and(|existing| existing.as_str().to_lowercase() == candidate_folded)
    });
    if !duplicate {
        hosts.push(candidate);
    }
}

fn allowed_hosts() -> io::Result<Vec<PathBuf>> {
    let mut hosts = vec![super::windows_host_install::current_host_path()?];
    if let Ok(super::windows_startup::OwnedInstall::ExactOwned(owned)) =
        super::windows_startup::resolve()
    {
        push_unique_host(&mut hosts, owned.definition().host_path().to_path_buf());
    }
    if let Ok(Some(client)) = rdx_control::WindowsHostClient::find() {
        if let Ok(running) = client.executable_path() {
            push_unique_host(&mut hosts, running);
        }
    }
    Ok(hosts)
}

fn remaining(targets: &[Target]) -> Option<String> {
    let mut lines = Vec::new();
    for target in targets {
        if let Some(text) = guidance_for(&target.inbound, Again::Nothing) {
            for line in text.lines() {
                if !lines.iter().any(|existing| existing == line) {
                    lines.push(line.to_owned());
                }
            }
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn after_allow_error(after: &[Target]) -> Option<io::Error> {
    let lines = remaining(after)?;
    let only_public = after
        .iter()
        .any(|target| target.inbound.is_public_network())
        && after.iter().all(|target| {
            target.plan.is_empty()
                && (target.inbound.is_admitted() || target.only_public_network_blocking)
        });
    if only_public {
        return Some(io::Error::other(
            rdx_words::FIREWALL_PUBLIC_NETWORK_AFTER_ALLOW,
        ));
    }
    Some(io::Error::other(format!(
        "Rules were changed, but inbound connections are still not admitted everywhere.\n{lines}"
    )))
}

fn explicit_failure(outcome: Elevation) -> io::Error {
    io::Error::other(match outcome {
        Elevation::Declined => {
            "Administrator approval was declined. No firewall rules changed.".to_owned()
        }
        outcome => failure_text(outcome).unwrap_or_default(),
    })
}

pub struct StatusReport {
    pub in_place: bool,
    pub public_network: bool,
    pub can_allow: bool,
    pub lan_profiles: u32,
    pub state: &'static str,
    pub lines: Vec<String>,
}

fn state_priority(state: &'static str) -> u8 {
    match state {
        "public network" => 6,
        "shielded" => 5,
        "blocked" => 4,
        "turned off" => 3,
        "missing" => 2,
        "unconfirmed" => 1,
        _ => 0,
    }
}

pub fn status() -> StatusReport {
    let targets = allowed_hosts().and_then(|hosts| {
        hosts
            .into_iter()
            .map(Target::read)
            .collect::<io::Result<Vec<_>>>()
    });
    match targets {
        Err(error) => StatusReport {
            in_place: false,
            public_network: false,
            can_allow: false,
            lan_profiles: 0,
            state: "unreadable",
            lines: vec![error.to_string()],
        },
        Ok(targets) => {
            let lan_profiles = targets
                .iter()
                .fold(0u32, |bits, target| bits | target.inbound.lan_profiles);
            let public_network = targets
                .iter()
                .any(|target| target.inbound.is_public_network());
            let can_allow = targets.iter().any(|target| !target.plan.is_empty());
            let lines = remaining(&targets);
            let state = targets
                .iter()
                .map(|target| target.inbound.summary_state())
                .max_by_key(|state| state_priority(state))
                .unwrap_or("admitted");
            if !can_allow && lines.is_none() {
                StatusReport {
                    in_place: true,
                    public_network: false,
                    can_allow: false,
                    lan_profiles,
                    state: "admitted",
                    lines: vec!["Windows Defender Firewall already admits this host.".to_owned()],
                }
            } else {
                StatusReport {
                    in_place: false,
                    public_network,
                    can_allow,
                    lan_profiles,
                    state,
                    lines: lines
                        .map(|lines| lines.lines().map(str::to_owned).collect())
                        .unwrap_or_default(),
                }
            }
        }
    }
}

/// `rdx host allow-firewall`: the explicit, idempotent form of the automatic step, which also
/// turns RDX's rules back on. One read per program, one script, one approval.
pub fn allow(output: &mut impl Write) -> io::Result<()> {
    settle_earlier(output, &mut || Ok(()))?;
    let targets = allowed_hosts()?
        .into_iter()
        .map(Target::read)
        .collect::<io::Result<Vec<_>>>()?;
    if targets.iter().all(|target| target.plan.is_empty()) {
        return match remaining(&targets) {
            None => writeln!(
                output,
                "Windows Defender Firewall already admits this host. No rules changed."
            ),
            Some(lines) => Err(io::Error::other(format!(
                "{lines}\nNo firewall rules changed."
            ))),
        };
    }
    let route = firewall::route();
    if route == Route::NoDesktop {
        return Err(io::Error::other("Windows cannot ask for administrator approval in this session (it has no desktop). No firewall rules changed."));
    }
    let mut plan = Plan::default();
    let mut lan_profiles = 0u32;
    for target in &targets {
        plan.lan |= target.plan.lan;
        plan.tailscale |= target.plan.tailscale;
        plan.changes.extend(target.plan.changes.iter().copied());
        plan.removals.extend(target.plan.removals.iter().cloned());
        lan_profiles |= target.inbound.lan_profiles;
    }
    writeln!(output, "{}", request_line(&plan, route, lan_profiles))?;
    output.flush()?;
    let entries: Vec<ProgramChanges<'_>> = targets
        .iter()
        .map(|target| ProgramChanges {
            plan: &target.plan,
            program: &target.program,
            names: &target.names,
        })
        .collect();
    let outcome = run(&firewall::change_script(&entries), route, &mut || Ok(()))?;
    if outcome != Elevation::Exited(0) {
        return Err(explicit_failure(outcome));
    }
    let after = targets
        .iter()
        .map(|target| Target::read(target.host.clone()))
        .collect::<io::Result<Vec<_>>>()
        .map_err(|_| {
            io::Error::other(
                "Rules were changed, but the firewall policy could not be read back to confirm them.",
            )
        })?;
    if let Some(error) = after_allow_error(&after) {
        return Err(error);
    }
    let after_lan_profiles = after
        .iter()
        .fold(0u32, |bits, target| bits | target.inbound.lan_profiles);
    match success_line(plan.lan, plan.tailscale, after_lan_profiles) {
        Some(line) => writeln!(output, "{line}"),
        None => Ok(()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rdx_win_desktop::firewall::Networks;

    fn inbound(lan: State, tailscale: State) -> Inbound {
        Networks { lan, tailscale }
    }

    fn all(state: State) -> Inbound {
        inbound(state, state)
    }

    fn development(tcp: Inbound, udp: Inbound) -> HostInbound {
        HostInbound {
            tcp,
            udp,
            lan_profiles: 0,
        }
    }

    const STATES: [State; 8] = [
        State::Admitted,
        State::PublicNetwork,
        State::Shielded,
        State::Blocked,
        State::TurnedOff,
        State::PromptBlocked,
        State::Unconfirmed,
        State::NoRule,
    ];

    const AGAIN: [Again; 4] = [Again::Asks, Again::Tries, Again::Nothing, Again::SignIn];

    fn program(path: &str) -> RuleProgram {
        RuleProgram::new(path).unwrap()
    }

    #[test]
    fn rule_names_are_stable_across_versions() {
        let development = program(
            r"\\?\C:\Profiles\Example User\AppData\Local\RDX\development\components\rdx-host-development-win32-x64\rdx-host.exe",
        );
        let names = rule_names(&development, "development");
        // SHA-256 of the lowercased plain path, first 12 hex digits.
        let tag = "04b8f78cab84";
        assert_eq!(
            names.tcp_private,
            RuleName {
                name: format!("RDX-development-host-TCP-{tag}-private"),
                display: format!("RDX host (development) TCP {tag} private networks"),
            }
        );
        assert_eq!(
            names.tcp_domain,
            RuleName {
                name: format!("RDX-development-host-TCP-{tag}-domain"),
                display: format!("RDX host (development) TCP {tag} domain networks"),
            }
        );
        assert_eq!(
            names.udp_domain,
            RuleName {
                name: format!("RDX-development-host-UDP-{tag}-domain"),
                display: format!("RDX host (development) UDP {tag} domain networks"),
            }
        );
        assert_eq!(
            names.udp_tailscale,
            RuleName {
                name: format!("RDX-development-host-UDP-{tag}-tailscale"),
                display: format!("RDX host (development) UDP {tag} Tailscale"),
            }
        );
        let release = program(
            r"C:\Profiles\Example User\AppData\Local\RDX\release\components\rdx-host-win32-x64\rdx-host.exe",
        );
        let names = rule_names(&release, "release");
        let tag = "2509432e9014";
        assert_eq!(
            names.tcp_tailscale.name,
            format!("RDX-release-host-TCP-{tag}-tailscale")
        );
        assert_eq!(
            names.udp_private.display,
            format!("RDX host (release) UDP {tag} private networks")
        );
        // Windows compares file names ignoring case, and so do the names.
        let shouting = program(
            r"C:\PROFILES\EXAMPLE USER\APPDATA\LOCAL\RDX\DEVELOPMENT\COMPONENTS\RDX-HOST-DEVELOPMENT-WIN32-X64\RDX-HOST.EXE",
        );
        assert_eq!(
            rule_names(&shouting, "development"),
            rule_names(&development, "development")
        );
        let other = program(
            r"C:\Profiles\Example User\AppData\Local\RDX\development\components\rdx-host-development-win32-x64-0123\rdx-host.exe",
        );
        assert_ne!(
            rule_names(&other, "development"),
            rule_names(&development, "development")
        );
    }

    fn plan(lan: bool, tailscale: bool) -> Plan {
        Plan {
            changes: vec![firewall::Change::Add(firewall::Shape {
                protocol: Protocol::Tcp,
                slot: firewall::Slot::Private,
            })],
            lan,
            tailscale,
            ..Plan::default()
        }
    }

    #[test]
    fn the_request_names_each_change_and_says_windows_may_ask_only_when_it_can() {
        assert_eq!(
            request_line(&plan(true, true), Route::Uac, 0),
            "Updating Windows Defender Firewall so other devices on the private LAN and Tailscale can connect to this host: adding inbound rules for rdx-host.exe. Windows may ask for administrator approval."
        );
        assert_eq!(
            request_line(&plan(true, false), Route::Elevated, 0),
            "Updating Windows Defender Firewall so other devices on the private LAN can connect to this host: adding inbound rules for rdx-host.exe."
        );
        let mut everything = plan(false, true);
        everything
            .changes
            .push(firewall::Change::Enable(firewall::Shape {
                protocol: Protocol::Udp,
                slot: firewall::Slot::Private,
            }));
        everything
            .removals
            .push("TCP Query User{x}C:\\RDX\\rdx-host.exe".into());
        assert!(request_line(&everything, Route::Elevated, 0).ends_with(
            "on Tailscale can connect to this host: adding inbound rules for rdx-host.exe, turning RDX's rules back on and removing the block rules Windows added for it from its own prompt."
        ));
        let mut only_removal = Plan {
            lan: true,
            ..Plan::default()
        };
        only_removal
            .removals
            .push("TCP Query User{x}C:\\RDX\\rdx-host.exe".into());
        assert!(request_line(&only_removal, Route::Uac, 0).contains(
            "connect to this host: removing the block rules Windows added for it from its own prompt. Windows may ask"
        ));
        assert_eq!(
            success_line(true, true, 0).as_deref(),
            Some(
                "Windows Defender Firewall now admits this host on the private LAN and Tailscale."
            )
        );
        assert_eq!(success_line(false, false, 0), None);
    }

    /// The tests that leave a change for the next one to wait for, or that start a change that
    /// would take it, share the one process-wide slot, so they take turns.
    pub(crate) fn slot_turn() -> MutexGuard<'static, ()> {
        static TURN: Mutex<()> = Mutex::new(());
        TURN.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A host path that no rule can name (a name ending in a dot), so that a start for it
    /// reaches neither Windows' consent prompt nor a rule: it can only say that the path cannot
    /// be named.
    pub(crate) fn unnameable_host() -> PathBuf {
        let host = std::env::temp_dir()
            .join("rdx-firewall-unnameable.")
            .join("rdx-host.exe");
        assert!(rule_program(&host).is_err(), "no rule can name it");
        host
    }

    fn ended() -> io::Error {
        io::Error::new(io::ErrorKind::Interrupted, "ended")
    }

    /// A change that runs until `answered` hears from the test, as Windows' consent prompt or
    /// an elevated PowerShell does.
    fn pending(route: Route) -> (Pending, std::sync::mpsc::Sender<()>) {
        let (answer, answered) = std::sync::mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            let _ = answered.recv();
            Elevation::Exited(0)
        });
        (Pending { worker, route }, answer)
    }

    /// Ending the wait (`x` in the interface, which keeps running) cannot withdraw Windows'
    /// consent request, and its approval still makes the change. The next change waits for that
    /// request, and says so, instead of raising a second one beside it; a later wait can be
    /// ended again and the request is still kept. An elevated change asks no one, so the line
    /// for it says only that it still runs.
    #[test]
    fn a_change_whose_wait_was_ended_is_waited_for_before_another_is_asked() {
        let _turn = slot_turn();
        for (route, line) in [
            (Route::Uac, EARLIER_AWAITS_APPROVAL),
            (Route::Elevated, EARLIER_RUNNING),
        ] {
            let (change, answer) = pending(route);
            let error = wait(change, &mut || Err(ended())).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);

            let mut shown = Vec::new();
            let again = settle_earlier(&mut shown, &mut || Err(ended()));
            assert_eq!(again.unwrap_err().kind(), io::ErrorKind::Interrupted);
            assert_eq!(String::from_utf8(shown).unwrap(), format!("{line}\n"));

            let mut shown = Vec::new();
            let mut answer = Some(answer);
            let approve = &mut || {
                if let Some(answer) = answer.take() {
                    answer.send(()).unwrap();
                }
                Ok(())
            };
            settle_earlier(&mut shown, approve).unwrap();
            assert_eq!(String::from_utf8(shown).unwrap(), format!("{line}\n"));
            assert!(earlier().is_none(), "nothing is left to wait for");
            let mut shown = Vec::new();
            settle_earlier(&mut shown, &mut || Ok(())).unwrap();
            assert!(shown.is_empty());
        }
    }

    /// A stop asked for while the policy is read (about a second, and the read cannot be ended
    /// early) ends the start before anything is said or Windows is asked. With a host path no
    /// rule can name, even a start without this guarantee would only say so.
    #[test]
    fn a_stop_during_the_policy_read_ends_the_start_before_anything_is_asked() {
        let _turn = slot_turn();
        let host = unnameable_host();
        let mut shown = Vec::new();
        let error = admit_before_listening(&host, true, &mut shown, &mut || Err(ended()));
        assert_eq!(error.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(shown.is_empty(), "{}", String::from_utf8_lossy(&shown));
    }

    #[test]
    fn a_declined_or_failed_change_lets_hosting_continue() {
        assert_eq!(failure_text(Elevation::Exited(0)), None);
        assert_eq!(failure_text(Elevation::Declined), None);
        assert_eq!(
            failure_text(Elevation::Exited(1)).as_deref(),
            Some("The Windows Defender Firewall change failed (PowerShell exit 1).")
        );
        assert_eq!(
            failure_text(Elevation::TimedOut).as_deref(),
            Some("The Windows Defender Firewall change did not finish within 2 minutes.")
        );
        assert_eq!(
            failure_text(Elevation::Failed).as_deref(),
            Some("The Windows Defender Firewall change could not start.")
        );
        assert_eq!(
            failure_text(Elevation::Unknown).as_deref(),
            Some("The Windows Defender Firewall change started, but its result could not be read.")
        );
        assert!(NO_DESKTOP.starts_with("Windows cannot ask for administrator approval in this session (it has no desktop), so RDX did not change"));
        assert_eq!(
            explicit_failure(Elevation::Declined).to_string(),
            "Administrator approval was declined. No firewall rules changed."
        );
        assert_eq!(
            explicit_failure(Elevation::Exited(5)).to_string(),
            "The Windows Defender Firewall change failed (PowerShell exit 5)."
        );
    }

    #[test]
    fn each_state_says_what_other_devices_cannot_reach() {
        let expected = [
            (State::PublicNetwork, rdx_words::FIREWALL_PUBLIC_NETWORK),
            (State::Shielded, "Windows Defender Firewall blocks all incoming connections on the private LAN and Tailscale, so other devices there cannot connect. RDX does not change that setting."),
            (State::Blocked, "Windows Defender Firewall has a block rule for this host on the private LAN and Tailscale, so other devices there cannot connect. RDX leaves that rule in place."),
            (State::PromptBlocked, "Windows Defender Firewall blocks this host on the private LAN and Tailscale with a rule Windows added from its own prompt, so other devices there cannot connect. The next start asks again."),
            (State::TurnedOff, "The Windows Defender Firewall rule for this host on the private LAN and Tailscale is turned off, so other devices there cannot connect. RDX leaves it off."),
            (State::NoRule, "Windows Defender Firewall has no inbound rule for this host on the private LAN and Tailscale, so other devices there cannot connect. The next start asks again."),
            (State::Unconfirmed, "Windows Defender Firewall does not show that this host is admitted on the private LAN and Tailscale, so other devices there may be unable to connect."),
        ];
        for (state, line) in expected {
            let text = guidance_for(&development(all(state), all(state)), Again::Asks);
            assert_eq!(text.as_deref(), Some(line), "{state:?}");
        }
        assert_eq!(
            guidance_for(
                &development(all(State::Admitted), all(State::Admitted)),
                Again::Asks
            ),
            None
        );
        let udp = guidance_for(
            &development(
                all(State::Admitted),
                inbound(State::NoRule, State::Admitted),
            ),
            Again::Tries,
        );
        assert_eq!(udp.as_deref(), Some("Windows Defender Firewall has no inbound UDP rule for this host on the private LAN, so video and desktop connections there cannot start. The next start tries again."));
        let udp_public = guidance_for(
            &development(
                all(State::Admitted),
                inbound(State::PublicNetwork, State::Admitted),
            ),
            Again::Nothing,
        );
        assert_eq!(
            udp_public.as_deref(),
            Some(rdx_words::FIREWALL_PUBLIC_NETWORK_UDP)
        );
        // Different states on the two networks are grouped per state, listener first.
        let mixed = guidance_for(
            &development(
                inbound(State::NoRule, State::Blocked),
                inbound(State::Admitted, State::Admitted),
            ),
            Again::Nothing,
        )
        .unwrap();
        let lines: Vec<&str> = mixed.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("block rule for this host on Tailscale,"));
        assert!(lines[1].ends_with("on the private LAN, so other devices there cannot connect."));
    }

    #[test]
    fn no_line_tells_the_user_to_run_a_command() {
        let mut texts: Vec<String> = [
            NO_DESKTOP,
            EARLIER_AWAITS_APPROVAL,
            EARLIER_RUNNING,
            rdx_words::FIREWALL_PUBLIC_NETWORK,
            rdx_words::FIREWALL_PUBLIC_NETWORK_UDP,
            rdx_words::FIREWALL_PUBLIC_NETWORK_AFTER_ALLOW,
        ]
        .map(str::to_owned)
        .to_vec();
        for outcome in [
            Elevation::Exited(2),
            Elevation::TimedOut,
            Elevation::Failed,
            Elevation::Unknown,
        ] {
            texts.extend(failure_text(outcome));
        }
        for route in [Route::Elevated, Route::Uac, Route::NoDesktop] {
            texts.push(request_line(&plan(true, true), route, 0));
            texts.push(request_line(
                &plan(true, true),
                route,
                firewall::PROFILE_DOMAIN,
            ));
        }
        for again in AGAIN {
            for tcp in STATES {
                for udp in STATES {
                    for (lan, tailscale) in
                        [(tcp, State::Admitted), (State::Admitted, tcp), (tcp, tcp)]
                    {
                        let inbound = development(inbound(lan, tailscale), inbound(udp, udp));
                        texts.extend(guidance_for(&inbound, again));
                    }
                }
            }
        }
        for text in texts {
            for forbidden in ["rdx host", "allow-firewall", "`", "Run ", "run ", "WebRTC"] {
                assert!(!text.contains(forbidden), "{forbidden:?} in {text}");
            }
        }
    }

    #[test]
    fn a_udp_gap_behind_a_tcp_problem_is_not_repeated() {
        let text = guidance_for(
            &development(inbound(State::NoRule, State::Admitted), all(State::NoRule)),
            Again::Asks,
        )
        .unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("no inbound rule for this host on the private LAN,"));
        assert!(lines[1].contains("no inbound UDP rule for this host on Tailscale,"));
        let shielded = guidance_for(
            &development(all(State::Shielded), all(State::Shielded)),
            Again::Asks,
        )
        .unwrap();
        assert_eq!(shielded.lines().count(), 1);
    }

    #[test]
    fn blocked_udp_is_reported_with_direct_connection_impact() {
        for udp in [
            State::Blocked,
            State::PromptBlocked,
            State::TurnedOff,
            State::NoRule,
            State::Unconfirmed,
        ] {
            let text = guidance_for(
                &development(all(State::Admitted), inbound(udp, State::Admitted)),
                Again::Nothing,
            )
            .expect("udp guidance");
            assert!(text.contains("UDP"), "{text}");
            assert!(!text.contains("WebRTC"), "{text}");
            assert!(text.contains("video and desktop connections"), "{text}");
        }
    }

    #[test]
    fn the_sign_in_variant_never_promises_a_prompt() {
        for state in [State::NoRule, State::PromptBlocked] {
            let text = startup_guidance(&development(all(state), all(State::Admitted))).unwrap();
            assert!(
                text.ends_with(" Sign-in starts do not ask for administrator approval."),
                "{text}"
            );
            assert!(!text.contains("next start"));
        }
    }

    fn target_for(
        path: &str,
        inbound: HostInbound,
        plan: Plan,
        only_public_network_blocking: bool,
    ) -> Target {
        let prog = program(path);
        let names = rule_names(&prog, "development");
        Target {
            host: PathBuf::from(path),
            program: prog,
            names,
            plan,
            inbound,
            only_public_network_blocking,
        }
    }

    #[test]
    fn summary_state_and_priority_cover_all_firewall_states() {
        let cases = [
            (
                development(
                    inbound(State::PublicNetwork, State::Shielded),
                    all(State::Admitted),
                ),
                "public network",
            ),
            (
                development(
                    inbound(State::Shielded, State::Blocked),
                    all(State::Admitted),
                ),
                "shielded",
            ),
            (
                development(inbound(State::Admitted, State::Blocked), all(State::NoRule)),
                "blocked",
            ),
            (
                development(
                    inbound(State::PromptBlocked, State::Admitted),
                    all(State::Admitted),
                ),
                "blocked",
            ),
            (
                development(
                    inbound(State::Admitted, State::Admitted),
                    inbound(State::TurnedOff, State::NoRule),
                ),
                "turned off",
            ),
            (
                development(
                    inbound(State::Admitted, State::Admitted),
                    inbound(State::NoRule, State::Unconfirmed),
                ),
                "missing",
            ),
            (
                development(
                    inbound(State::Admitted, State::Unconfirmed),
                    all(State::Admitted),
                ),
                "unconfirmed",
            ),
            (
                development(all(State::Admitted), all(State::Admitted)),
                "admitted",
            ),
        ];
        for (inbound, expected) in cases {
            assert_eq!(inbound.summary_state(), expected);
        }

        let ordered = [
            "public network",
            "shielded",
            "blocked",
            "turned off",
            "missing",
            "unconfirmed",
            "admitted",
        ];
        for pair in ordered.windows(2) {
            assert!(
                state_priority(pair[0]) > state_priority(pair[1]),
                "{} vs {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn remaining_deduplicates_identical_lines_across_targets() {
        let first = target_for(
            r"C:\RDX\a\rdx-host.exe",
            development(inbound(State::NoRule, State::Blocked), all(State::Admitted)),
            Plan::default(),
            false,
        );
        let second = target_for(
            r"C:\RDX\b\rdx-host.exe",
            development(
                inbound(State::NoRule, State::Admitted),
                inbound(State::Admitted, State::TurnedOff),
            ),
            Plan::default(),
            false,
        );
        let text = remaining(&[first, second]).expect("remaining lines");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].contains("block rule for this host on Tailscale"));
        assert!(lines[1].contains("no inbound rule for this host on the private LAN"));
        assert!(lines[2].contains("UDP rule for this host on Tailscale is turned off"));
    }

    #[test]
    fn push_unique_host_rejects_invalid_and_non_host_paths_and_deduplicates() {
        let mut hosts = vec![PathBuf::from(r"C:\RDX\rdx-host.exe")];
        push_unique_host(&mut hosts, PathBuf::from(r"\\?\C:\RDX\RDX-HOST.EXE"));
        push_unique_host(&mut hosts, PathBuf::from(r"C:\RDX\other.exe"));
        push_unique_host(&mut hosts, PathBuf::from(r"C:\RDX\rdx.exe"));
        push_unique_host(
            &mut hosts,
            PathBuf::from(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\RDX\rdx-host.exe"),
        );
        push_unique_host(&mut hosts, PathBuf::from(r"C:\RDX.\rdx-host.exe"));
        let too_long = format!(r"C:\{}\rdx-host.exe", "a".repeat(260));
        push_unique_host(&mut hosts, PathBuf::from(too_long));
        assert_eq!(hosts, vec![PathBuf::from(r"C:\RDX\rdx-host.exe")]);

        let second = PathBuf::from(r"C:\Program Files\RDX\rdx-host.exe");
        push_unique_host(&mut hosts, second.clone());
        assert_eq!(hosts, vec![PathBuf::from(r"C:\RDX\rdx-host.exe"), second]);

        let unicode_first = PathBuf::from(r"C:\RDX\Zoë\rdx-host.exe");
        let mut unicode_hosts = vec![unicode_first.clone()];
        push_unique_host(
            &mut unicode_hosts,
            PathBuf::from(r"C:\RDX\ZOË\rdx-host.exe"),
        );
        push_unique_host(
            &mut unicode_hosts,
            PathBuf::from(r"\\?\C:\RDX\ZOË\RDX-HOST.EXE"),
        );
        assert_eq!(unicode_hosts, vec![unicode_first]);
        assert_eq!(
            rule_names(&program(r"C:\RDX\Zoë\rdx-host.exe"), "development"),
            rule_names(&program(r"C:\RDX\ZOË\rdx-host.exe"), "development")
        );
    }

    #[test]
    fn after_allow_error_returns_public_after_allow_only_when_no_other_blocker_remains() {
        let public_only = target_for(
            r"C:\RDX\rdx-host.exe",
            HostInbound {
                tcp: inbound(State::PublicNetwork, State::Admitted),
                udp: inbound(State::PublicNetwork, State::Admitted),
                lan_profiles: firewall::PROFILE_PUBLIC,
            },
            Plan::default(),
            true,
        );
        let admitted_second = target_for(
            r"C:\Program Files\RDX\rdx-host.exe",
            development(all(State::Admitted), all(State::Admitted)),
            Plan::default(),
            false,
        );
        assert_eq!(
            after_allow_error(&[public_only, admitted_second])
                .unwrap()
                .to_string(),
            rdx_words::FIREWALL_PUBLIC_NETWORK_AFTER_ALLOW
        );

        let public_and_tailscale_blocked = target_for(
            r"C:\RDX\rdx-host.exe",
            HostInbound {
                tcp: inbound(State::PublicNetwork, State::Blocked),
                udp: inbound(State::PublicNetwork, State::Blocked),
                lan_profiles: firewall::PROFILE_PUBLIC,
            },
            Plan::default(),
            false,
        );
        let tailscale_error = after_allow_error(&[public_and_tailscale_blocked])
            .unwrap()
            .to_string();
        assert_ne!(
            tailscale_error,
            rdx_words::FIREWALL_PUBLIC_NETWORK_AFTER_ALLOW
        );
        assert!(tailscale_error.contains(rdx_words::FIREWALL_PUBLIC_NETWORK));
        assert!(tailscale_error.contains("block rule for this host on Tailscale"));

        let public_and_private_shielded = target_for(
            r"C:\RDX\rdx-host.exe",
            HostInbound {
                tcp: inbound(State::PublicNetwork, State::Admitted),
                udp: inbound(State::PublicNetwork, State::Admitted),
                lan_profiles: firewall::PROFILE_PUBLIC,
            },
            Plan::default(),
            false,
        );
        let shielded_error = after_allow_error(&[public_and_private_shielded])
            .unwrap()
            .to_string();
        assert_ne!(
            shielded_error,
            rdx_words::FIREWALL_PUBLIC_NETWORK_AFTER_ALLOW
        );
        assert!(shielded_error.contains("not admitted everywhere"));
    }

    #[test]
    fn domain_only_profile_uses_domain_network_wording() {
        let domain_inbound = HostInbound {
            tcp: inbound(State::NoRule, State::Admitted),
            udp: all(State::Admitted),
            lan_profiles: firewall::PROFILE_DOMAIN,
        };
        let text = guidance_for(&domain_inbound, Again::Nothing).unwrap();
        assert!(text.contains("on the domain network,"), "{text}");
        assert!(!text.contains("private LAN"), "{text}");

        let domain_and_tailscale = HostInbound {
            tcp: all(State::Blocked),
            udp: all(State::Admitted),
            lan_profiles: firewall::PROFILE_DOMAIN,
        };
        let both = guidance_for(&domain_and_tailscale, Again::Nothing).unwrap();
        assert!(
            both.contains("on the domain network and Tailscale,"),
            "{both}"
        );

        assert!(request_line(
            &plan(true, false),
            Route::Elevated,
            firewall::PROFILE_DOMAIN
        )
        .contains("on the domain network can connect"));
        assert_eq!(
            success_line(true, true, firewall::PROFILE_DOMAIN).as_deref(),
            Some("Windows Defender Firewall now admits this host on the domain network and Tailscale.")
        );

        let domain_and_public = HostInbound {
            tcp: inbound(State::NoRule, State::Admitted),
            udp: all(State::Admitted),
            lan_profiles: firewall::PROFILE_DOMAIN | firewall::PROFILE_PUBLIC,
        };
        let domain_and_public_text = guidance_for(&domain_and_public, Again::Nothing).unwrap();
        assert!(
            domain_and_public_text.contains("on the domain network,"),
            "{domain_and_public_text}"
        );
        assert!(
            !domain_and_public_text.contains("private LAN"),
            "{domain_and_public_text}"
        );
        assert_eq!(
            network_names(
                true,
                true,
                firewall::PROFILE_DOMAIN | firewall::PROFILE_PUBLIC
            ),
            Some("the domain network and Tailscale")
        );

        let mixed = HostInbound {
            tcp: inbound(State::NoRule, State::Admitted),
            udp: all(State::Admitted),
            lan_profiles: firewall::PROFILE_PRIVATE | firewall::PROFILE_DOMAIN,
        };
        let mixed_text = guidance_for(&mixed, Again::Nothing).unwrap();
        assert!(mixed_text.contains("on the private LAN,"), "{mixed_text}");

        for lan_profiles in [
            0,
            firewall::PROFILE_PRIVATE,
            firewall::PROFILE_PRIVATE | firewall::PROFILE_DOMAIN,
            firewall::PROFILE_PUBLIC,
        ] {
            assert_eq!(
                network_names(true, false, lan_profiles),
                Some("the private LAN"),
                "lan_profiles={lan_profiles:#x}"
            );
            assert_eq!(
                network_names(true, true, lan_profiles),
                Some("the private LAN and Tailscale"),
                "lan_profiles={lan_profiles:#x}"
            );
        }
    }
}
