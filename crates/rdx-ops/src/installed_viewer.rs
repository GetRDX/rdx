#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use super::owner_client::OwnerEndpoint;
use super::{owner_client::Connection, refusal, this_computer};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use rdx_control::client_owner::{PromptId, SelectionId, WatchId};
use rdx_control::{
    app_bridge::JoinFailure,
    client_owner::{
        wire::{self, TerminalCommand as Command, TerminalEvent as Event},
        AttemptKey, AttemptPhase, HistoricalResult, OwnerInstance, RequestId, RequestMode,
        ResultToken, TransferKey,
    },
    invalid, ViewerOutcome,
};
use std::{
    future::Future,
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

// Why a join failed, as the app bridge says it.
mod failure;
use failure::{failed, failed_detail, probed_detail};
pub use failure::{
    failed_as, failure_detail, failure_kind, JoinFailureDetail, TailscaleFailureKind,
};
mod typed_join;
pub use typed_join::{join_typed, join_typed_detailed};

// The interface's window of its own is the Direct join `rdx join` makes.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod direct_viewer;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use direct_viewer::{saved_handle_for, DirectEvent, DirectTarget, DirectViewer};
// The applications a host shows alone, asked and settled without a window: `rdx stream` and the
// agent's `list_apps` use them, and the agent also on Linux.
#[cfg(any(
    target_os = "macos",
    target_os = "windows",
    all(target_os = "linux", feature = "agent-mcp")
))]
mod apps;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod stream;
#[cfg(feature = "agent-mcp")]
pub use apps::{listing_for_agent, open_named};
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub use stream::{decide, listing_of, settled, stream_with_front, Answer, Decision, MAX_ANSWER};

/// Whom a join is made for, as its path asks them: a terminal (`rdx join`, `rdx stream`), or
/// the app bridge, which has none (`app_bridge::join`).
pub trait JoinFront {
    /// An error once the join is to end (Ctrl+C, a closed input).
    fn check(&mut self) -> io::Result<()>;
    /// The host asks for a pairing code: the prompt begins, or an error ends the join.
    fn begin_code(&mut self) -> io::Result<()>;
    /// The code typed so far, once it is whole.
    fn poll_code(&mut self) -> io::Result<Option<wire::PairingCode>>;
    fn end_code(&mut self);
    /// The RDX app is about to be launched for the session.
    fn launching(&mut self) -> io::Result<()>;
}

/// Finds a typed Tailscale target. One that is this computer is an error like a name that
/// is not known: nothing is connected to for it. `this` is the read of this computer's own
/// Tailscale node, which only a typed address is held against.
fn resolve(
    value: &str,
    this: impl Future<Output = Option<rdx_session::SelfDevice>>,
) -> io::Result<Result<rdx_session::PublicTarget, rdx_session::ResolveError>> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(this_computer::resolve_other(value, this)))
}

/// Refuses a typed address on this network that is among `own`, this computer's addresses
/// there, before anything is asked of it. Any other text is for the caller to judge.
fn refuse_own_lan_address(value: &str, own: &[IpAddr]) -> io::Result<()> {
    match value.parse::<Ipv4Addr>() {
        Ok(ip) if ip.is_private() => this_computer::refuse_lan(ip.into(), own).map_err(invalid),
        _ => Ok(()),
    }
}

/// The Tailscale host a typed `value` names, for a question that is asked of it without a
/// desktop session. `own` and `this` are what this computer is known by (`this_computer`):
/// a value that is this computer is no target.
#[cfg(any(test, target_os = "macos", target_os = "windows", target_os = "linux"))]
fn target(
    value: &str,
    own: &[IpAddr],
    this: impl Future<Output = Option<rdx_session::SelfDevice>>,
) -> io::Result<rdx_session::PublicTarget> {
    refuse_own_lan_address(value, own)?;
    resolve(value, this)?.map_err(|error| invalid(&error.to_string()))
}

fn wire_target(target: rdx_session::PublicTarget) -> rdx_control::viewer::Target {
    match target {
        rdx_session::PublicTarget::Literal(address) => rdx_control::viewer::Target::Literal {
            address: address.to_string(),
        },
        rdx_session::PublicTarget::Selected { endpoints, node } => {
            rdx_control::viewer::Target::Selected {
                endpoints: endpoints
                    .as_slice()
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                node: node.as_str().to_owned(),
            }
        }
    }
}

/// What `rdx join` sends for its target, and the Tailscale host the target names, if it names
/// one: that host is asked itself when the viewer owner cannot say why the join failed
/// (`refusal`).
#[derive(Clone, Debug)]
struct Joined {
    target: wire::Target,
    host: Option<rdx_session::PublicTarget>,
    /// The name the target was typed as, when it was a Tailscale name: a failed join says it.
    name: Option<String>,
    /// The id of the saved host the target was typed as, when it was an id: a host that
    /// fails to prove it is that pairing is told so in words that name it.
    saved_id: Option<String>,
}

/// What a typed `value` is joined as. `own` holds this computer's addresses on its networks
/// and `this` is the read of its own Tailscale node (`this_computer`): a value that is this
/// computer is refused, and no target is made of it.
fn join_target(
    value: &str,
    own: &[IpAddr],
    this: impl Future<Output = Option<rdx_session::SelfDevice>>,
) -> io::Result<Joined> {
    let value = without_default_port(value);
    refuse_own_lan_address(value, own)?;
    if let Some(ip) = lan_address(value) {
        let target = wire::Target::Lan {
            route: SocketAddr::new(ip.into(), rdx_control::PUBLIC_PORT).to_string(),
            saved: None,
            expected_instance: None,
        };
        return Ok(Joined {
            target,
            host: None,
            name: None,
            saved_id: None,
        });
    }
    let resolved = resolve(value, this)?.map_err(|error| invalid(&join_error(value, &error)))?;
    Ok(on_tailscale(value, resolved))
}

/// What a join of `value`, which Tailscale resolved to `resolved`, is joined as.
fn on_tailscale(value: &str, resolved: rdx_session::PublicTarget) -> Joined {
    let target = wire::Target::Tailscale {
        target: wire_target(resolved.clone()),
        expected_instance: None,
    };
    let name = resolved.expected_node().map(|_| value.to_owned());
    let host = Some(resolved);
    Joined {
        target,
        host,
        name,
        saved_id: None,
    }
}

/// A saved host that a typed id named: the pairing its join is pinned to.
struct SavedHost {
    id: String,
    handle: [u8; 16],
}

/// What a typed join target is joined as: the text the join goes on with, and the pairing it
/// is pinned to when the text was an id.
struct Typed {
    value: String,
    saved: Option<SavedHost>,
}

/// What a typed join target is joined as. The id of a saved host (`rdx devices`) is that
/// host's saved address, and the join then goes on as if the address had been typed, with
/// the difference that it is pinned to the pairing the id names (`joined_for`). An id that
/// cannot be joined is refused in words; any other text is the target itself.
fn typed_target(value: &str) -> io::Result<Typed> {
    use crate::devices::{host_by_id, HostById};
    match host_by_id(value) {
        HostById::NotSaved => Ok(Typed {
            value: value.to_owned(),
            saved: None,
        }),
        HostById::Address {
            address,
            id,
            handle,
        } => Ok(Typed {
            value: address,
            saved: Some(SavedHost { id, handle }),
        }),
        HostById::Refused(sentence) => Err(invalid(&sentence)),
    }
}

/// What `rdx join` sends for a typed target. An address on this network was saved as a hint
/// that goes stale, so the id of a saved host carries the pairing it names: the viewer owner
/// then connects with that pairing and nothing else, and a host that answers at the address
/// without being it fails to authenticate, where a join by address takes whichever saved
/// pairing answers there.
fn joined_for(
    typed: Typed,
    own: &[IpAddr],
    this: impl Future<Output = Option<rdx_session::SelfDevice>>,
) -> io::Result<Joined> {
    let mut joined = join_target(&typed.value, own, this)?;
    if let Some(SavedHost { id, handle }) = typed.saved {
        if let wire::Target::Lan { saved, .. } = &mut joined.target {
            *saved = Some(handle);
            joined.saved_id = Some(id);
        }
    }
    Ok(joined)
}

/// The address on this network that `value`, without its default port, is, where it is one.
fn lan_address(value: &str) -> Option<Ipv4Addr> {
    value.parse::<Ipv4Addr>().ok().filter(Ipv4Addr::is_private)
}

/// Whether reaching `value` as [`machine`] does reads this computer's saved pairings: the id
/// of a saved host is looked up among them, and a host on this network is asked through one.
/// It reads nothing itself.
pub fn reads_saved_pairings(value: &str) -> bool {
    crate::devices::is_whole_id(value) || lan_address(without_default_port(value)).is_some()
}

/// A computer other than this one, as a typed target reaches it for a question that is asked
/// of its host without a desktop session (`rdx update <machine>`).
#[derive(Debug, Clone)]
pub enum Machine {
    /// A Tailscale host, by the node and addresses the name or address resolved to.
    Tailscale(rdx_session::PublicTarget),
    /// A host on this network, asked through the saved pairing the id named, or the one
    /// that is saved at the address.
    Lan {
        route: SocketAddr,
        saved: Option<[u8; 16]>,
    },
}

/// What a typed `value` names, as `rdx join` takes it: the id of a saved host, an address on
/// this network, or a Tailscale name or address. None where it is this computer, which a
/// join refuses and a question about a host's build has no network host to ask.
pub fn machine(value: &str) -> io::Result<Option<Machine>> {
    let typed = typed_target(value)?;
    let own = this_computer::lan_addresses();
    let joined = match joined_for(typed, &own, this_computer::tailscale()) {
        Err(error) if is_this_computer(&error) => return Ok(None),
        found => found?,
    };
    machine_of(&joined.target, joined.host.as_ref())
        .map(Some)
        .ok_or_else(|| invalid("That target could not be resolved."))
}

/// The host a join's `target` names, with the Tailscale host it resolved to, if any.
fn machine_of(target: &wire::Target, host: Option<&rdx_session::PublicTarget>) -> Option<Machine> {
    match (target, host) {
        (wire::Target::Lan { route, saved, .. }, _) => Some(Machine::Lan {
            route: route.parse().ok()?,
            saved: *saved,
        }),
        (wire::Target::Tailscale { .. }, Some(host)) => Some(Machine::Tailscale(host.clone())),
        (wire::Target::Tailscale { .. }, None) => None,
    }
}

/// What a person types after `rdx update` to reach `machine`, and so what a sentence about it
/// calls it: the saved id or the name the join was typed with, and otherwise its address.
fn update_word(machine: &Machine, name: Option<&str>, saved_id: Option<&str>) -> String {
    if let Some(typed) = saved_id.or(name) {
        return typed.to_owned();
    }
    match machine {
        Machine::Lan { route, .. } => route.ip().to_string(),
        Machine::Tailscale(host) => host
            .endpoints()
            .first()
            .map_or_else(String::new, |address| {
                address.socket_addr().ip().to_string()
            }),
    }
}

/// A target with RDX's own port (`192.0.2.20:49379`, `studio:49379`,
/// `[2001:db8::1]:49379`) is the bare target; any other port stays an error.
pub fn without_default_port(value: &str) -> &str {
    let host = value
        .rsplit_once(':')
        .filter(|(_, port)| port.parse::<u16>().ok() == Some(rdx_control::PUBLIC_PORT))
        .map(|(host, _)| host);
    match host {
        Some(host)
            if (!host.is_empty() && !host.contains([':', '[', ']']))
                || (host.starts_with('[')
                    && host.ends_with(']')
                    && host[1..host.len() - 1]
                        .parse::<std::net::Ipv6Addr>()
                        .is_ok()) =>
        {
            host
        }
        _ => value,
    }
}

const LAN_HINT: &str = "For a computer on this network, use the address its rdx host shows, for example rdx join 192.0.2.20, or the id of a host you paired with, as rdx devices lists it.";

/// Tailscale's reasons, reworded where a person joining over the LAN would be misled.
pub fn join_error(value: &str, error: &rdx_session::ResolveError) -> String {
    use rdx_session::ResolveError;
    match error {
        ResolveError::InvalidAddress if value.contains(':') && !value.contains('%') => format!(
            "'{value}' includes a port RDX does not use. Use the address alone, as rdx host shows it, for example rdx join 192.0.2.20."
        ),
        ResolveError::NotRunning => format!(
            "'{value}' isn't a Tailscale device here because Tailscale isn't running or signed in. {LAN_HINT}"
        ),
        ResolveError::Authority(error) => format!(
            "'{value}' isn't a Tailscale device here because Tailscale isn't available ({error}). {LAN_HINT}"
        ),
        ResolveError::NotFound => format!("{error}. {LAN_HINT}"),
        _ => error.to_string(),
    }
}

fn saved_handle_at_route(inventory: &OwnerInventory, route: &str) -> Option<[u8; 16]> {
    if inventory.partial {
        return None;
    }
    let mut matching = inventory
        .devices
        .iter()
        .filter(|device| device.route == route);
    let device = matching.next()?;
    (matching.next().is_none()
        && matches!(&device.state, wire::SavedDeviceState::Authenticated { .. }))
    .then_some(device.handle)
}

/// Whether the viewer owner refused an open because the host offers no Direct session.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn is_direct_unavailable(error: &io::Error) -> bool {
    error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<OwnerError>())
        .is_some_and(|cause| cause.code == wire::ErrorCode::DirectUnavailable)
}

/// Whether this platform's build can have the RDX app, and what a join is told where it
/// cannot.
#[cfg(target_os = "macos")]
const APP_PLATFORM: (bool, &str) = (
    cfg!(target_arch = "aarch64"),
    "The native RDX app requires macOS arm64.",
);
#[cfg(target_os = "windows")]
const APP_PLATFORM: (bool, &str) = (
    cfg!(target_arch = "x86_64"),
    "The native RDX app requires Windows x64.",
);
#[cfg(target_os = "linux")]
const APP_PLATFORM: (bool, &str) = (
    cfg!(any(target_arch = "x86_64", target_arch = "aarch64")),
    "The native RDX app requires Linux x64 or arm64.",
);

/// What a join is told in a build without the app, and what the interface says in the place
/// of its list there: where the app is had.
pub const NO_APP_ON_CHANNEL: &str = "The native RDX app is unavailable on this channel. \
    Install a development build of rdx to join with it.";

/// What a join is told where no app is installed and verified.
const APP_ABSENT: &str = "The native RDX app is not installed and verified for this CLI.";

/// What a join is told to do where the app this CLI pins cannot be launched.
const APP_FIX: &str = "Run rdx update; the next join installs the RDX app the new rdx pins.";

/// Whether a join can launch the RDX app, which every join opens: this build has it, this
/// computer can run it, and `installed_app` finds one it can launch (on macOS the installed,
/// verified app; on Windows and Linux the verified app installed or in the cache). A refusal
/// says what to do where there is something to do.
pub fn require_app<T>(installed_app: impl FnOnce() -> io::Result<T>) -> io::Result<()> {
    check_app(super::component::has_app(), installed_app)
}

/// `require_app` in a build that has the RDX app or not (`component::has_app`): every
/// development build, and a macOS release build whose pins name the app. A build without it
/// never looks the app up.
fn check_app<T>(has_app: bool, installed_app: impl FnOnce() -> io::Result<T>) -> io::Result<()> {
    app_found(has_app, installed_app).map_err(AppRefusal::told)
}

/// Why no app can make a join.
enum AppRefusal {
    /// This build has no app (`component::has_app`).
    OffChannel,
    /// This computer cannot have the app; the words say which can.
    OffPlatform(&'static str),
    /// The lookup found no app installed and verified.
    Absent,
    /// The lookup found an app or a pin it cannot launch, and says why.
    Unlaunchable(io::Error),
    /// The lookup itself failed, for a reason it did not mark.
    Failed(io::Error),
}

impl AppRefusal {
    /// What a join is told, with what to do where there is something to do.
    fn told(self) -> io::Error {
        match self {
            Self::OffChannel => invalid(NO_APP_ON_CHANNEL),
            Self::OffPlatform(words) => invalid(words),
            Self::Absent => invalid(&format!("{APP_ABSENT} {APP_FIX}")),
            Self::Unlaunchable(error) => invalid(&format!("{error} {APP_FIX}")),
            Self::Failed(error) => error,
        }
    }

    /// Why a join fails for this, as the app bridge says it.
    fn kind(&self) -> JoinFailure {
        match self {
            Self::OffChannel | Self::OffPlatform(_) | Self::Absent => JoinFailure::AppMissing,
            Self::Unlaunchable(_) => JoinFailure::PinMismatch,
            Self::Failed(error) => failure_kind(error),
        }
    }
}

/// Whether this build has the app and the lookup finds one it can launch.
fn app_found<T>(
    has_app: bool,
    installed_app: impl FnOnce() -> io::Result<T>,
) -> Result<(), AppRefusal> {
    use super::component::AppLookupError;
    app_possible(has_app)?;
    let error = match installed_app() {
        Ok(_) => return Ok(()),
        Err(error) => error,
    };
    let marked = error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<AppLookupError>());
    Err(match marked {
        Some(AppLookupError::Absent(_)) => AppRefusal::Absent,
        Some(AppLookupError::InvalidPin(_) | AppLookupError::Mismatch(_)) => {
            AppRefusal::Unlaunchable(error)
        }
        None => AppRefusal::Failed(error),
    })
}

/// Whether this build on this computer can have the app at all, which needs no lookup.
fn app_possible(has_app: bool) -> Result<(), AppRefusal> {
    let (is_app_platform, not_app_platform) = APP_PLATFORM;
    if !has_app {
        return Err(AppRefusal::OffChannel);
    }
    if !is_app_platform {
        return Err(AppRefusal::OffPlatform(not_app_platform));
    }
    Ok(())
}

/// The RDX app a join launches, found as the bridge's join finds it (`typed_join`): possible
/// in this build and on this computer, found by the lookup, then installed as needed. Nothing
/// cancels it, as nothing cancels `rdx update --reopen-app`: a request answered once has let
/// go of the bridge's input before it is read. The path is the app's bundle on macOS and its
/// executable on Windows.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn app_to_hand() -> Result<std::path::PathBuf, JoinFailure> {
    use super::component::{ensure, has_app, Component};
    app_found(has_app(), super::component::app_available).map_err(|refused| refused.kind())?;
    let app = ensure(Component::App, &mut || Ok(false)).map_err(|error| failure_kind(&error))?;
    #[cfg(target_os = "macos")]
    let app = app
        .viewer_path()
        .map_err(|error| failure_kind(&error))?
        .to_path_buf();
    Ok(app)
}

/// `rdx join <target>`, with `--display <n>` the display to start on, using a caller-provided
/// [`JoinFront`] (such as the CLI's terminal).
pub fn join_with_front<F: JoinFront>(
    value: &str,
    display: Option<u8>,
    output: &mut impl Write,
    capture_front: impl FnOnce() -> io::Result<F>,
) -> io::Result<()> {
    let showing = Showing {
        display,
        ..Showing::default()
    };
    join_impl(value, showing, output, capture_front)
}

/// What a join asks the app to show beyond its target: one display (`rdx join --display`) or
/// one application's window (`rdx stream`). The default is the host's main display.
#[derive(Clone, Copy, Default)]
struct Showing<'a> {
    display: Option<u8>,
    app: Option<&'a str>,
}

fn join_impl<F: JoinFront>(
    value: &str,
    showing: Showing<'_>,
    output: &mut impl Write,
    capture_front: impl FnOnce() -> io::Result<F>,
) -> io::Result<()> {
    // A join this build or this computer cannot make, which needs no lookup, is refused before
    // anything is prepared.
    app_possible(super::component::has_app()).map_err(AppRefusal::told)?;
    let typed = typed_target(value)?;
    let mut front = capture_front()?;
    let own = this_computer::lan_addresses();
    let joined = joined_for(typed, &own, this_computer::tailscale())?;
    front.check()?;
    writeln!(output, "{}", messages::PREPARING)?;
    output.flush()?;
    require_app(super::component::app_available)?;
    join_once(joined, showing, &mut front, output)
}

fn join_once<F: JoinFront>(
    mut joined: Joined,
    showing: Showing<'_>,
    terminal: &mut F,
    output: &mut impl Write,
) -> io::Result<()> {
    let bundle = super::component::ensure(super::component::Component::App, &mut || {
        terminal.check()?;
        Ok(false)
    })?;
    terminal.launching()?;
    let mut connection = Connection::launch(&bundle, &mut || terminal.check())?;
    // A target typed as an address takes the one saved pairing that answers there. One typed
    // as the id of a saved host already names its pairing, which is not looked up again.
    if let wire::Target::Lan {
        route,
        saved: saved @ None,
        ..
    } = &mut joined.target
    {
        let inventory = inventory(&mut connection, &mut || terminal.check());
        terminal.check()?;
        if let Ok(inventory) = inventory {
            *saved = saved_handle_at_route(&inventory, route);
        }
        connection = connection.reconnect(&mut || terminal.check())?;
    }
    hand_over(connection, joined, showing, terminal, output)
}

/// Opens the session `joined` names on `connection`, the launched app's owner, and hands it
/// to the app. A join that fails after the owner bound its attempt cancels that attempt and
/// waits for it to end.
fn hand_over<F: JoinFront>(
    mut connection: Connection,
    joined: Joined,
    showing: Showing<'_>,
    terminal: &mut F,
    output: &mut impl Write,
) -> io::Result<()> {
    let mut key = None;
    let result = direct(&mut connection, joined, showing, terminal, output, &mut key);
    terminal.end_code();
    if result.is_err() {
        if let Some(key) = key {
            if drain(&mut connection, key).is_err() {
                return Err(failed(
                    JoinFailure::Unconfirmed,
                    "Connection failed and session cleanup is unconfirmed. Check the viewer before joining again.",
                ));
            }
        }
    }
    connection.close();
    drop(connection);
    result
}

fn direct<F: JoinFront>(
    connection: &mut Connection,
    joined: Joined,
    showing: Showing<'_>,
    terminal: &mut F,
    output: &mut impl Write,
    current: &mut Option<AttemptKey>,
) -> io::Result<()> {
    let request =
        RequestId::new().map_err(|_| invalid("Could not create a connection request."))?;
    let Joined {
        target,
        host,
        name,
        saved_id,
    } = joined;
    let asked = host.as_ref();
    let build_asked = machine_of(&target, asked).map(|machine| {
        (
            update_word(&machine, name.as_deref(), saved_id.as_deref()),
            machine,
        )
    });
    let version = build_asked
        .as_ref()
        .map(|(word, machine)| (machine, word.as_str()));
    connection.send(
        &Command::Open {
            request,
            mode: RequestMode::Direct,
            target,
            detail: None,
            display: showing.display,
            app: showing.app.map(str::to_owned),
        },
        &mut || terminal.check(),
    )?;
    let mut renewed = Instant::now();
    let mut sequence = 0;
    let mut prompt = None;
    let mut last_phase = None;
    let mut failure = None;
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        terminal.check()?;
        if Instant::now() >= deadline {
            return Err(failed(
                JoinFailure::TimedOut,
                "The connection did not finish within its startup deadline.",
            ));
        }
        if let Some(key) = *current {
            renew(connection, key, &mut renewed, &mut sequence, &mut || {
                terminal.check()
            })?;
            if let Some((id, expires)) = prompt {
                if Instant::now() >= expires {
                    return Err(invalid(
                        "The pairing code expired. Run join again with a fresh host code.",
                    ));
                }
                match terminal.poll_code() {
                    Ok(Some(code)) => {
                        connection.send(
                            &Command::Code {
                                attempt: key,
                                prompt: id,
                                code,
                            },
                            &mut || terminal.check(),
                        )?;
                        terminal.end_code();
                        prompt = None;
                    }
                    Ok(None) => (),
                    Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                        writeln!(output, "\n{CODE_PROMPT}")?;
                        output.flush()?;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        if let Some(event) = connection.poll()? {
            match event {
                Event::Bound { owner, attempt }
                    if current.is_none()
                        && owner == connection.owner
                        && attempt.owner == owner
                        && attempt.request == request =>
                {
                    *current = Some(attempt)
                }
                Event::NeedCode {
                    attempt,
                    prompt: id,
                    expires_in_ms,
                } if Some(attempt) == *current && prompt.is_none() => {
                    terminal.begin_code()?;
                    prompt = Some((
                        id,
                        Instant::now() + Duration::from_millis(expires_in_ms.min(120_000)),
                    ));
                    write_code_prompt(output)?;
                }
                Event::Progress { attempt, phase } if Some(attempt) == *current => {
                    if last_phase != Some(phase) && prompt.is_none() {
                        if let Some(message) = progress_message(phase) {
                            writeln!(output, "{message}")?;
                            output.flush()?;
                        }
                    }
                    last_phase = Some(phase);
                }
                Event::ReadyToTransfer { key, token, .. }
                    if Some(key.attempt) == *current
                        && key.owner == connection.owner
                        && prompt.is_none() =>
                {
                    terminal.check()?;
                    let result = release(connection, key, token, &mut || terminal.check());
                    // Release may already have committed when its acknowledgement is lost.
                    // Never cancel GUI ownership or create a second session to resolve it.
                    *current = None;
                    result?;
                    writeln!(output, "{}", messages::HANDED_OFF)?;
                    return output.flush();
                }
                Event::Error { code } => {
                    if current.is_none() {
                        return Err(join_failure(
                            code,
                            asked,
                            name.as_deref(),
                            saved_id.as_deref(),
                            version,
                            terminal,
                        ));
                    }
                    failure = Some(code);
                }
                Event::Ended { attempt, outcome } if Some(attempt) == *current => {
                    *current = None;
                    return Err(if outcome == ViewerOutcome::CleanupUncertain {
                        failed(
                            JoinFailure::Unconfirmed,
                            "Session cleanup is unconfirmed. Check the viewer before joining again.",
                        )
                    } else if let Some(code) = failure {
                        join_failure(
                            code,
                            asked,
                            name.as_deref(),
                            saved_id.as_deref(),
                            version,
                            terminal,
                        )
                    } else {
                        invalid("The desktop session ended before the viewer accepted it.")
                    });
                }
                _ => return Err(invalid("Unexpected viewer owner response.")),
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
pub fn direct_for_test<F: JoinFront>(
    connection: &mut Connection,
    target: wire::Target,
    terminal: &mut F,
    output: &mut impl Write,
    current: &mut Option<AttemptKey>,
) -> io::Result<()> {
    direct_showing_for_test(
        connection,
        target,
        Showing::default(),
        terminal,
        output,
        current,
    )
}

/// As [`direct_for_test`], for `rdx join --display` and `rdx stream`.
#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
fn direct_showing_for_test<F: JoinFront>(
    connection: &mut Connection,
    target: wire::Target,
    showing: Showing<'_>,
    terminal: &mut F,
    output: &mut impl Write,
    current: &mut Option<AttemptKey>,
) -> io::Result<()> {
    direct(
        connection,
        Joined {
            target,
            host: None,
            name: None,
            saved_id: None,
        },
        showing,
        terminal,
        output,
        current,
    )
}

/// A step of `attempt` as a newer owner would frame it, with a name this build does not know.
/// The codec here never writes one, so tests of what reads it build the frame themselves.
#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
pub fn later_step_frame(attempt: AttemptKey) -> Vec<u8> {
    let step = serde_json::json!({"kind": "step", "attempt": attempt, "step": "codec_chosen"});
    let payload = serde_json::to_vec(&step).unwrap();
    let mut frame = ((payload.len() + 2) as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(&[wire::PROTOCOL, 4]);
    frame.extend_from_slice(&payload);
    frame
}

fn release(
    connection: &mut Connection,
    key: TransferKey,
    token: ResultToken,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let sent = connection.send(
        &Command::Release {
            attempt: key.attempt,
            transfer: key.transfer,
        },
        check,
    );
    if sent.is_ok() {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match connection.wait(deadline, &mut || Ok(())) {
                Ok(Event::Transferred { key: actual }) if actual == key => {
                    return Ok(());
                }
                Ok(Event::TransferResult {
                    key: actual,
                    result: HistoricalResult::Committed,
                }) if actual == key => return Ok(()),
                Ok(Event::Progress { attempt, .. }) if attempt == key.attempt => (),
                // Only a join that asked for steps is sent one, and `rdx join` never asks.
                Ok(Event::Step { attempt, .. }) if attempt == key.attempt => (),
                _ => break,
            }
        }
    }
    connection.close();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let result = (|| {
            let mut query = connection.reconnect(&mut || Ok(()))?;
            let query_token = ResultToken::parse(token.as_bytes())
                .map_err(|_| invalid("Invalid transfer receipt."))?;
            query.send(
                &Command::ResultQuery {
                    key,
                    token: query_token,
                },
                &mut || Ok(()),
            )?;
            query.wait(deadline, &mut || Ok(()))
        })();
        match result {
            Ok(Event::TransferResult {
                key: actual,
                result,
            }) if actual == key => match result {
                HistoricalResult::Committed => return Ok(()),
                HistoricalResult::NotCommitted => {
                    return Err(invalid(
                        "The viewer did not take ownership of this session.",
                    ));
                }
                HistoricalResult::Pending => std::thread::sleep(Duration::from_millis(100)),
                HistoricalResult::Unknown => break,
            },
            _ => break,
        }
    }
    // The release may have committed with its acknowledgement lost: the app may own it.
    Err(failed(
        JoinFailure::Unconfirmed,
        "Viewer ownership could not be confirmed. Check the existing viewer before joining again.",
    ))
}

fn renew(
    connection: &mut Connection,
    key: AttemptKey,
    renewed: &mut Instant,
    sequence: &mut u64,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    if renewed.elapsed() >= Duration::from_secs(1) {
        *sequence = sequence
            .checked_add(1)
            .ok_or_else(|| invalid("Viewer renewal limit reached."))?;
        connection.send(
            &Command::Renew {
                attempt: key,
                sequence: *sequence,
            },
            check,
        )?;
        *renewed = Instant::now();
    }
    Ok(())
}

fn drain(connection: &mut Connection, key: AttemptKey) -> io::Result<()> {
    connection.send(&Command::Cancel { attempt: key }, &mut || Ok(()))?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match connection.wait(deadline, &mut || Ok(()))? {
            Event::Ended { attempt, outcome } if attempt == key => {
                return if outcome == ViewerOutcome::CleanupUncertain {
                    Err(invalid("Session cleanup is unconfirmed."))
                } else {
                    Ok(())
                };
            }
            // In-flight attempt events buffered before the owner receives `Command::Cancel`
            // are still valid until `Event::Ended` confirms cleanup.
            Event::Progress { attempt, .. }
            | Event::NeedCode { attempt, .. }
            | Event::Step { attempt, .. }
                if attempt == key => {}
            Event::ReadyToTransfer { key: transfer, .. }
                if transfer.attempt == key && transfer.owner == connection.owner => {}
            Event::Error { .. } => (),
            _ => return Err(invalid("Session cleanup is unconfirmed.")),
        }
    }
}

/// What `rdx join` prints when the owner reports `phase`. The terminal interface shows the
/// same words for the same phases.
pub fn progress_message(phase: AttemptPhase) -> Option<&'static str> {
    match phase {
        AttemptPhase::Starting => Some("Starting the connection…"),
        AttemptPhase::Pairing => Some("Verifying the pairing code…"),
        AttemptPhase::Connecting => Some("Connecting to the host…"),
        AttemptPhase::Negotiating => Some("Waiting for the desktop…"),
        AttemptPhase::TransferPending => Some("Confirming the viewer is ready…"),
        AttemptPhase::Stopping => Some("Closing the connection…"),
        _ => None,
    }
}

/// The error `rdx join` ends with for the reason the owner gave. The owner has no code for a
/// host that does not allow this device, nor for which step of the connection failed, so the
/// Tailscale host the join named (`name` as it was typed) is asked itself, once, when the
/// code is one a refusal hides behind, and what that finds decides the words
/// (`refusal::failure`). A host that is of another build than this one ends the connection
/// before it says anything, so where that is what was found (or, on this network, where the
/// owner reports a failed connection) the host is asked once which build it runs, and the
/// words say which side is older (`version`: the host and what `rdx update` is given to reach
/// it). Every other end keeps the owner's words. Ctrl+C ends the wait for the host's answer.
fn join_failure<F: JoinFront>(
    code: wire::ErrorCode,
    asked: Option<&rdx_session::PublicTarget>,
    name: Option<&str>,
    saved_id: Option<&str>,
    version: Option<(&Machine, &str)>,
    terminal: &mut F,
) -> io::Error {
    if let Some(error) = saved_host_failure(code, saved_id) {
        return error;
    }
    // A host without Direct sessions is fixed on the host, which is named as `rdx update`
    // takes it where the join knows how.
    if code == wire::ErrorCode::DirectUnavailable {
        let machine = version.map_or("<machine>", |(_, word)| word);
        return invalid(&rdx_words::direct_unavailable(machine));
    }
    let mut goes_on = || terminal.check().is_ok();
    let Some(host) = asked.filter(|_| refusal::may_be_refusal(code)) else {
        let is_lan_failure = code == wire::ErrorCode::ConnectionFailed;
        let other_build = version
            .filter(|(machine, _)| matches!(machine, Machine::Lan { .. }) && is_lan_failure)
            .and_then(|version| other_build(version, &owner_reason(code), &mut goes_on));
        return other_build.map_or_else(|| owner_error(code), |said| invalid(&said));
    };
    let found = refusal::ask(host, &mut goes_on);
    if found.is_refusal() {
        return failed_detail(
            JoinFailureDetail::tailscale(
                JoinFailure::NotAllowed,
                TailscaleFailureKind::NotPermitted,
            ),
            refusal::NOT_ALLOWED,
        );
    }
    let said = refusal::failure(&owner_reason(code), found, name, host);
    if refusal::may_be_other_build(found) {
        if let Some(said) = version.and_then(|version| other_build(version, &said, &mut goes_on)) {
            return failed_detail(
                JoinFailureDetail::tailscale(
                    JoinFailure::Other,
                    TailscaleFailureKind::OtherVersion,
                ),
                &said,
            );
        }
    }
    let (causes, is_relayed) = crate::local_facts::read_causes_and_relayed(host.expected_node());
    let lines = crate::local_facts::join_failure_lines(host.expected_node());
    failed_detail(
        probed_detail(code, found, &causes, is_relayed),
        &closing(code, &said, &lines),
    )
}

/// What a join that failed over another build ends with, from the host's own answer to which
/// build it runs. None where it was not asked in time, answered nothing that says so, or the
/// two computers' builds are not told apart. `error` is what the join would end with
/// otherwise, which a finding over the same protocol numbers does not hide.
fn other_build(
    (machine, word): (&Machine, &str),
    error: &str,
    goes_on: &mut dyn FnMut() -> bool,
) -> Option<String> {
    let finding = crate::update::explain_failed_join(machine, goes_on)?;
    Some(finding.sentence_after(error, word, word))
}

/// What a join by the id of a saved host ends with when the host at its address did not
/// authenticate as that pairing. The owner connects with the pinned pairing only, so this is
/// the code it gives for another computer answering there; the join by id names the pairing
/// in the words, where the owner's own say only that verification failed.
fn saved_host_failure(code: wire::ErrorCode, saved_id: Option<&str>) -> Option<io::Error> {
    let id = saved_id?;
    (code == wire::ErrorCode::AuthenticationFailed)
        .then(|| invalid(&crate::devices::not_that_host(id)))
}

#[derive(Debug)]
struct OwnerError {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    code: wire::ErrorCode,
    message: std::borrow::Cow<'static, str>,
}

impl std::fmt::Display for OwnerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for OwnerError {}

pub fn owner_error(code: wire::ErrorCode) -> io::Error {
    use wire::ErrorCode::*;
    let message = match code {
        InvalidRequest => "The viewer rejected this connection request.",
        Unavailable => rdx_words::STORE_UNAVAILABLE,
        Busy => "This host is already in use, or the viewer has reached its session limit.",
        Expired => "The connection or pairing code expired.",
        Cancelled => "Connection cancelled.",
        ConnectionFailed => rdx_words::CONNECTION_FAILED,
        AuthenticationFailed => {
            "Host identity verification failed or the selected hosting instance changed."
        }
        PairingFailed => messages::PAIRING_FAILED,
        CleanupUncertain => {
            "Session cleanup is unconfirmed. Check the viewer before joining again."
        }
        Internal => "The viewer could not complete this connection.",
        // The owner does not name the host: the words stand in for it.
        DirectUnavailable => {
            let words = rdx_words::direct_unavailable("<machine>");
            return owner_said(code, words);
        }
    };
    owner_said(code, message)
}

/// The owner's words for `code` as the reason that more is said after: for a failed
/// connection, without its next step, which would come before the specific ones that follow
/// (what asking the host found, the local Tailscale's causes). Every other code is its words.
pub fn owner_reason(code: wire::ErrorCode) -> String {
    match code {
        wire::ErrorCode::ConnectionFailed => rdx_words::CONNECTION_FAILED_REASON.to_owned(),
        other => owner_error(other).to_string(),
    }
}

/// `reason` as the reason that more is said after, for one that was worded as `owner_error`
/// words it (see [`owner_reason`]).
pub fn reason_before_more(reason: &str) -> &str {
    if reason == rdx_words::CONNECTION_FAILED {
        rdx_words::CONNECTION_FAILED_REASON
    } else {
        reason
    }
}

/// What a failed join ends with: `said`, which began with [`owner_reason`] for `code`, and the
/// `lines` the local Tailscale showed after it. Where nothing follows the reason, it ends as
/// `owner_error` words it, with its next step; where something does, that is the next step.
pub fn closing(code: wire::ErrorCode, said: &str, lines: &[String]) -> String {
    if lines.is_empty() && said == owner_reason(code) {
        return owner_error(code).to_string();
    }
    crate::local_facts::with_causes(said, lines)
}

fn owner_said(
    code: wire::ErrorCode,
    message: impl Into<std::borrow::Cow<'static, str>>,
) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        OwnerError {
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            code,
            message: message.into(),
        },
    )
}

/// Whether `error` is the refusal of a target that is this computer.
fn is_this_computer(error: &io::Error) -> bool {
    error.to_string() == this_computer::REFUSAL
}

/// `rdx host status <target>`. A target that is this computer has no host to ask over the
/// network, and the question that has an answer there is what its own host is doing.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub fn status(value: &str, output: &mut impl Write) -> io::Result<()> {
    let own = this_computer::lan_addresses();
    let target = target(value, &own, this_computer::tailscale());
    let is_isolated = super::discovery::state_dir_override().is_some();
    status_of(target, is_isolated, output)
}

/// What `status` prints for what its target was found to be (`target`): this computer's own
/// host, read here (`own_host`, which reads nothing in a run `RDX_STATE_DIR` isolates), or
/// what another computer's host answers.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn status_of(
    target: io::Result<rdx_session::PublicTarget>,
    is_isolated: bool,
    output: &mut impl Write,
) -> io::Result<()> {
    let target = match target {
        Err(error) if is_this_computer(&error) => {
            let written = crate::own_host::write(is_isolated, output);
            return written.map_err(|error| invalid(&error));
        }
        found => found?,
    };
    let status = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(rdx_session::Session::query_status(&target))
        .map_err(|error| match refusal::words(error) {
            Some(words) => invalid(words),
            None => invalid(&error.to_string()),
        })?;
    writeln!(
        output,
        "{}",
        serde_json::to_string(&super::discovery::PublicHostStatus::from(&status.status))?
    )
}

pub struct OwnerInventory {
    pub owner: OwnerInstance,
    pub devices: Vec<wire::SavedDevice>,
    pub partial: bool,
}

fn inventory(
    connection: &mut Connection,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<OwnerInventory> {
    let mut inventory = OwnerInventory {
        owner: connection.owner,
        devices: Vec::new(),
        partial: false,
    };
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut after = None;
    loop {
        let page = (|| {
            connection.send(&Command::List { after }, check)?;
            connection.wait(deadline.min(Instant::now() + Duration::from_secs(5)), check)
        })();
        let (devices, next, partial) = match page {
            Ok(Event::Devices {
                devices,
                next,
                partial,
            }) if devices
                .first()
                .is_none_or(|device| after.is_none_or(|after| device.handle > after)) =>
            {
                (devices, next, partial)
            }
            _ => {
                inventory.partial = true;
                break;
            }
        };
        inventory.devices.extend(devices);
        inventory.partial |= partial;
        if next.is_none() {
            break;
        }
        if inventory.devices.len() >= 128 || Instant::now() >= deadline {
            inventory.partial = true;
            break;
        }
        after = next;
        match connection.reconnect(check) {
            Ok(next) if next.owner == inventory.owner => *connection = next,
            _ => {
                inventory.partial = true;
                break;
            }
        }
    }
    Ok(inventory)
}

/// The saved LAN computers as a viewer owner reports them, read over a connection of its own so
/// the discovery connection and its watch are left alone.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn saved_lan_inventory(
    endpoint: &OwnerEndpoint,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<OwnerInventory> {
    let mut connection = endpoint.connect(check)?;
    inventory(&mut connection, check)
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub struct InstalledDiscovery {
    connection: Option<Connection>,
    endpoint: OwnerEndpoint,
    watch: WatchId,
    rows: Vec<wire::DiscoveryRow>,
    partial: bool,
    renewed: Instant,
    is_browse: bool,
    /// The owner took the request for the steps of the attempts opened on this watch.
    has_steps: bool,
    /// The rows are what the owner last said. False from the moment a viewer hands the
    /// connection back until the owner's next snapshot is read.
    has_current_snapshot: bool,
    /// Why the owner's list is incomplete, as it last said. Only an owner that was asked for
    /// an explained list says so.
    cause: Option<wire::DiscoveryCause>,
    /// What macOS answers the viewer's own Local Network check, as the owner last said. Only
    /// an owner that was asked for a checked list says so, and only a macOS viewer checks.
    #[cfg(target_os = "macos")]
    local_network: Option<wire::LocalNetworkAnswer>,
}

/// What a discovery start asks for beyond a plain watch. Each is a field the owner wire
/// gained after the last: an owner from before one ends the connection that sent it.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Clone, Copy, Default)]
struct Asked {
    mode: Option<wire::DiscoveryMode>,
    detail: Option<wire::AttemptDetail>,
    list: Option<wire::ListDetail>,
}

/// What the installed viewer turned down of a browse start in this run. An older viewer
/// refuses a request by ending the connection that made it, so what was refused once is not
/// asked for again in the run, also not after the viewer was updated under it: a refused
/// request costs every discovery start a connection.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Declined {
    /// The checked list: the explained list and what the viewer's Local Network check found.
    /// It is the newest of the three, so a viewer that knows no explained list is not asked
    /// for it either.
    pub is_checked: bool,
    /// The explained list: why it is incomplete, and the hosts that gave no answer.
    pub is_list: bool,
    /// The steps inside a join's phases. The explained list is the newer of the two, so a
    /// viewer that knows no steps is not asked for it either.
    pub is_steps: bool,
}

/// How a discovery start went: the watch, or a start the owner refused. An owner from before
/// browse mode, or from before a terminal could ask for steps, cannot decode the request and
/// ends that one connection without an answer. The connection comes back so that a caller
/// with less to ask for can reach the same owner again, and with it the error its end
/// produced: for a caller with nothing less to ask for, that is why no watch started.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
type Begun = Result<InstalledDiscovery, (Connection, io::Error)>;

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl InstalledDiscovery {
    /// Starts a watch that lists every available host on this network, over the connection to
    /// a viewer owner the caller just launched from the viewer it verified. It first asks for
    /// everything: a checked list, and the steps of the attempts opened on the watch. An
    /// installed viewer that knows less ends the connection that asked, and the same owner
    /// is then asked for less: for the explained list, for the steps without the explained
    /// list, then for browsing
    /// alone, which `has_steps` reports, and one from before browse mode for the plain watch,
    /// which `is_browse` reports. Each refusal costs one more connection, before anything is
    /// opened, and what `declined` says the viewer turned down before is not asked for.
    /// `declined` is set the moment a request is refused and not when a watch has started,
    /// so a caller knows of it also when the start then fails.
    pub fn browse_on(
        mut connection: Connection,
        declined: &mut Declined,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        let mode = Some(wire::DiscoveryMode::Browse);
        let detail = Some(wire::AttemptDetail::Steps);
        let browse = Asked {
            mode,
            ..Asked::default()
        };
        let steps = Asked { detail, ..browse };
        let list = Some(wire::ListDetail::Explained);
        let explained = Asked { list, ..steps };
        let list = Some(wire::ListDetail::Checked);
        let checked = Asked { list, ..steps };
        if !declined.is_checked && !declined.is_list && !declined.is_steps {
            let is_declined = &mut declined.is_checked;
            match Self::begin_or_note(connection, checked, is_declined, check)? {
                Ok(source) => return Ok(source),
                Err(reconnected) => connection = reconnected,
            }
        }
        if !declined.is_list && !declined.is_steps {
            let is_declined = &mut declined.is_list;
            match Self::begin_or_note(connection, explained, is_declined, check)? {
                Ok(source) => return Ok(source),
                Err(reconnected) => connection = reconnected,
            }
        }
        if !declined.is_steps {
            let is_declined = &mut declined.is_steps;
            match Self::begin_or_note(connection, steps, is_declined, check)? {
                Ok(source) => return Ok(source),
                Err(reconnected) => connection = reconnected,
            }
        }
        // The caller learns that browsing was turned down from the watch it gets.
        match Self::begin_or_note(connection, browse, &mut false, check)? {
            Ok(source) => Ok(source),
            Err(reconnected) => {
                let plain = Self::begin(reconnected, Asked::default(), check)?;
                plain.map_err(|(_, error)| error)
            }
        }
    }

    /// Starts the watch `asked` asks for. When the owner turns the request down, that is
    /// noted in `is_declined` before anything else is tried, and what comes back is a new
    /// connection to the same owner, for a start that asks for less.
    fn begin_or_note(
        connection: Connection,
        asked: Asked,
        is_declined: &mut bool,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Result<Self, Connection>> {
        match Self::begin(connection, asked, check)? {
            Ok(source) => Ok(Ok(source)),
            Err((closed, _)) => {
                *is_declined = true;
                closed.reconnect(check).map(Err)
            }
        }
    }

    /// Starts a plain watch over a connection the caller made to a viewer owner: one it just
    /// launched, or a second connection to one that is already running. The owner counts what
    /// is new from the moment each watch starts, so the second is how a caller that already
    /// holds a watch gets one with a fresh baseline. `detail` is sent only to an owner that
    /// took it on another watch, so a connection that ends here is not read as a refusal: no
    /// other start follows, and the error is the one that end produced.
    pub fn watch_on(
        connection: Connection,
        detail: Option<wire::AttemptDetail>,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        let asked = Asked {
            detail,
            ..Asked::default()
        };
        Self::begin(connection, asked, check)?.map_err(|(_, error)| error)
    }

    fn begin(
        mut connection: Connection,
        asked: Asked,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Begun> {
        let Asked { mode, detail, list } = asked;
        let is_extended = mode.is_some() || detail.is_some() || list.is_some();
        let answer = connection
            .send(&Command::DiscoverStart { mode, detail, list }, check)
            .and_then(|()| connection.wait(Instant::now() + Duration::from_secs(3), check));
        match answer {
            Ok(Event::DiscoverySnapshot {
                watch,
                rows,
                partial,
                cause,
                local_network,
            }) => {
                let mut source = Self::watching(connection, watch, asked);
                (source.rows, source.partial) = (rows, partial);
                source.keep_explanation(cause, local_network);
                Ok(Ok(source))
            }
            Ok(Event::Error { code }) => Err(owner_error(code)),
            Ok(_) => Err(unanswered()),
            Err(error) if is_extended && is_refusal(&error, check) => Ok(Err((connection, error))),
            Err(error) => Err(error),
        }
    }

    /// A watch the owner just began for what `asked` asked for, before any of its rows.
    fn watching(connection: Connection, watch: WatchId, asked: Asked) -> Self {
        Self {
            endpoint: connection.endpoint(),
            connection: Some(connection),
            watch,
            rows: Vec::new(),
            partial: false,
            renewed: Instant::now(),
            is_browse: asked.mode.is_some(),
            has_steps: asked.detail.is_some(),
            has_current_snapshot: true,
            cause: None,
            #[cfg(target_os = "macos")]
            local_network: None,
        }
    }

    /// Keeps why the owner's list is incomplete and what the viewer's Local Network check
    /// found, where an interface says them.
    fn keep_explanation(
        &mut self,
        cause: Option<wire::DiscoveryCause>,
        local_network: Option<wire::LocalNetworkAnswer>,
    ) {
        {
            self.cause = cause;
        }
        #[cfg(target_os = "macos")]
        {
            self.local_network = local_network;
        }
        #[cfg(not(target_os = "macos"))]
        let _ = local_network;
    }

    /// A watch over a connection a test holds the other end of, as the owner would have
    /// answered its start. `has_steps` is whether it took the request for steps with it.
    #[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
    pub fn for_test(
        connection: Connection,
        watch: WatchId,
        is_browse: bool,
        has_steps: bool,
    ) -> Self {
        Self {
            endpoint: connection.endpoint(),
            connection: Some(connection),
            watch,
            rows: Vec::new(),
            partial: false,
            renewed: Instant::now(),
            is_browse,
            has_steps,
            has_current_snapshot: true,
            cause: None,
            local_network: None,
        }
    }

    /// Whether this watch lists every available host, and lets a row be opened again.
    pub fn is_browse(&self) -> bool {
        self.is_browse
    }
    /// Whether the owner reports the steps inside the phases of the attempts opened on this
    /// watch. An owner that does also takes the request with an open on another connection.
    pub fn has_steps(&self) -> bool {
        self.has_steps
    }
    /// Whether `poll` returns the owner's current list. After a session it does not until the
    /// owner has answered again, and a caller that shows the list keeps the one it has.
    pub fn has_current_snapshot(&self) -> bool {
        self.has_current_snapshot
    }
    /// Why the list `poll` returned is incomplete, where the owner said. None for a whole
    /// list, which the owner cannot send a cause with, and for an incomplete one it gave no
    /// cause for.
    pub fn cause(&self) -> Option<wire::DiscoveryCause> {
        self.cause
    }
    /// What macOS answers the viewer's own Local Network check, as the owner last said. None
    /// from an owner that was not asked for a checked list, and from one with no answer yet.
    #[cfg(target_os = "macos")]
    pub fn local_network(&self) -> Option<wire::LocalNetworkAnswer> {
        self.local_network
    }
    /// Where this viewer owner can be reached for a listing of its own, so a thread other than
    /// the one driving discovery can ask without touching the discovery connection.
    pub fn endpoint(&self) -> OwnerEndpoint {
        self.endpoint.clone()
    }

    /// The connection to the owner, unless a viewer was opened on it and has it now.
    fn connected(&mut self) -> io::Result<&mut Connection> {
        let connection = self.connection.as_mut();
        connection.ok_or_else(|| invalid("Discovery is owned by an active viewer."))
    }

    pub fn poll(&mut self) -> io::Result<(Vec<wire::DiscoveryRow>, bool)> {
        let watch = self.watch;
        if self.renewed.elapsed() >= Duration::from_secs(1) {
            let connection = self.connected()?;
            connection.send(&Command::DiscoverPoll { watch }, &mut || Ok(()))?;
            self.renewed = Instant::now();
        }
        for _ in 0..8 {
            match self.connected()?.poll()? {
                Some(Event::DiscoverySnapshot {
                    watch,
                    rows,
                    partial,
                    cause,
                    local_network,
                }) if watch == self.watch => {
                    self.rows = rows;
                    self.partial = partial;
                    self.keep_explanation(cause, local_network);
                    {
                        self.has_current_snapshot = true;
                    }
                }
                // Steps are best effort, and one that strays here ends no watch over it.
                Some(Event::Step { .. }) => {}
                Some(Event::Error { code }) => return Err(owner_error(code)),
                Some(_) => return Err(invalid("Unexpected discovery response.")),
                None => break,
            }
        }
        Ok((
            if self.partial {
                Vec::new()
            } else {
                self.rows.clone()
            },
            self.partial,
        ))
    }
    pub fn dismiss(&mut self, selection: SelectionId) -> io::Result<()> {
        let watch = self.watch;
        let dismiss = Command::DiscoverDismiss { watch, selection };
        self.connected()?.send(&dismiss, &mut || Ok(()))?;
        self.rows.retain(|row| row.selection != selection);
        Ok(())
    }
    pub fn open(
        &mut self,
        target: ManagedTarget,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<ManagedViewer> {
        let mut connection = self
            .connection
            .take()
            .ok_or_else(|| invalid("A managed viewer is already active."))?;
        let request =
            RequestId::new().map_err(|_| invalid("Could not create a connection request."))?;
        let command = managed_command(target, request, self.watch);
        connection.send(&command, check)?;
        Ok(ManagedViewer {
            connection,
            request,
            watch: Some(self.watch),
            prompt: None,
            key: None,
            prior: None,
            opened: false,
            connected: false,
            ended: None,
            stopping: false,
            stopped: false,
            renewed: Instant::now(),
            watch_renewed: Instant::now(),
            sequence: 0,
            was_pairing_refused: false,
            has_sent_code: false,
            is_owner_stopping: false,
        })
    }
    pub fn resume(&mut self, viewer: ManagedViewer) -> io::Result<()> {
        if !viewer.stopped || viewer.ended == Some(ViewerOutcome::CleanupUncertain) {
            return Err(invalid("Viewer cleanup is unconfirmed."));
        }
        self.connection = Some(viewer.connection);
        self.rows.clear();
        {
            self.has_current_snapshot = false;
        }
        self.renewed = Instant::now() - Duration::from_secs(2);
        Ok(())
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn unanswered() -> io::Error {
    invalid("Invalid discovery response.")
}

/// Whether a failed start with a mode, or with a request for steps, means the owner does not
/// know what it was asked. Only a cancel, a timeout and a malformed answer are failures;
/// everything else is read as a refusal, because the error an owner's close produces differs
/// by platform. A wrong "refused" costs one reconnect and yields a watch that does less; a
/// wrong "failed" would leave no discovery at all.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn is_refusal(error: &io::Error, check: &mut impl FnMut() -> io::Result<()>) -> bool {
    let is_failure = matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::InvalidData
    );
    !is_failure && check().is_ok()
}

/// A device a status check observed, by the address that answered and the instance it named.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn tailscale_target(address: SocketAddr, host: rdx_session::HostIdentity) -> wire::Target {
    wire::Target::Tailscale {
        target: rdx_control::viewer::Target::Selected {
            endpoints: vec![address.to_string()],
            node: host.node,
        },
        expected_instance: Some(host.instance),
    }
}

/// A computer on this network by its address, with the saved pairing and the hosting instance
/// to expect there, where they are known.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn saved_lan_target(
    route: SocketAddr,
    saved: Option<[u8; 16]>,
    instance: Option<rdx_control::HostInstance>,
) -> wire::Target {
    wire::Target::Lan {
        route: route.to_string(),
        saved,
        expected_instance: instance,
    }
}

/// The request that opens a managed session. A managed open must name the hosting instance it
/// expects, or the owner turns it away. It never asks for steps: it goes out on the watch's
/// connection, whose start asked, and the owner keeps that for the connection.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn managed_command(target: ManagedTarget, request: RequestId, watch: WatchId) -> Command {
    let mode = RequestMode::Managed;
    let target = match target {
        ManagedTarget::Tailscale { address, host } => tailscale_target(address, host),
        ManagedTarget::SavedLan {
            route,
            handle,
            instance,
        } => saved_lan_target(route, Some(handle), Some(instance)),
        ManagedTarget::UnpairedLan { route, instance } => {
            saved_lan_target(route, None, Some(instance))
        }
        ManagedTarget::Observed(selection) => {
            return Command::OpenObserved {
                watch,
                selection,
                request,
            }
        }
    };
    Command::Open {
        request,
        mode,
        target,
        detail: None,
        display: None,
        app: None,
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub enum ManagedTarget {
    Tailscale {
        address: SocketAddr,
        host: rdx_session::HostIdentity,
    },
    Observed(SelectionId),
    /// A paired computer on this network, by the owner's own handle for the pairing. The
    /// owner connects with the saved pairing, so no code is asked for, and refuses the open if
    /// another hosting instance answers.
    SavedLan {
        route: SocketAddr,
        handle: [u8; 16],
        instance: rdx_control::HostInstance,
    },
    /// A computer on this network by its address, with the hosting instance its unauthenticated
    /// status answer named. The owner uses a saved pairing that answers there, or asks for the
    /// host's code, and refuses the open if the authenticated instance is another one.
    UnpairedLan {
        route: SocketAddr,
        instance: rdx_control::HostInstance,
    },
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub struct ManagedViewer {
    connection: Connection,
    watch: Option<WatchId>,
    watch_renewed: Instant,
    prompt: Option<(PromptId, Instant)>,
    request: RequestId,
    key: Option<AttemptKey>,
    prior: Option<AttemptKey>,
    opened: bool,
    connected: bool,
    ended: Option<ViewerOutcome>,
    stopping: bool,
    stopped: bool,
    renewed: Instant,
    sequence: u64,
    /// The owner said the host turned the pairing code down in the attempt that just ended.
    was_pairing_refused: bool,
    /// A code was sent in this attempt and the owner has not said yet what became of it.
    has_sent_code: bool,
    /// The owner reported this attempt as stopping, whether or not this side asked for that.
    is_owner_stopping: bool,
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub enum ViewerEvent {
    Rejected,
    NeedCode {
        expires: Instant,
    },
    /// The host approved the pairing that the code sent in this attempt asked for, and the
    /// owner saved it. The owner starts connecting only after that, so its first report of
    /// connecting after a code says so; the desktop may still be refused afterwards.
    CodeAccepted,
    Opened,
    Connected,
    Ended(ViewerOutcome),
    Stopped(ViewerOutcome),
    /// The owner accepted the request and bound an attempt to it. This and the two below are
    /// what the terminal interface shows of a join in progress.
    Bound,
    /// The attempt moved to this phase, or the owner said it again. The first report of the
    /// desktop opening and of it showing are `Opened` and `Connected`, and the report that a
    /// code was accepted is `CodeAccepted`; every other report comes here.
    Phase(AttemptPhase),
    /// Why the owner is about to end the bound attempt. An error that arrives once the owner
    /// reported the attempt as stopping, or after its end, is not reported: it may only
    /// answer something this side sent before it knew, such as a pairing code.
    Failure(wire::ErrorCode),
    /// A step inside the phase the bound attempt is in. Only a viewer on a watch that asked
    /// for steps hears any, from an owner that knows them, and never one it has no name for.
    /// A step may be missing: the owner drops one sooner than it lets it wait.
    Step(wire::AttemptStep),
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl ManagedViewer {
    #[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
    pub fn open_for_test(
        mut connection: Connection,
        target: wire::Target,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Self> {
        let request =
            RequestId::new().map_err(|_| invalid("Could not create a connection request."))?;
        let command = Command::Open {
            request,
            mode: RequestMode::Managed,
            target,
            detail: None,
            display: None,
            app: None,
        };
        command.validate()?;
        connection.send(&command, check)?;
        Ok(Self {
            connection,
            request,
            watch: None,
            prompt: None,
            key: None,
            prior: None,
            opened: false,
            connected: false,
            ended: None,
            stopping: false,
            stopped: false,
            renewed: Instant::now(),
            watch_renewed: Instant::now(),
            sequence: 0,
            was_pairing_refused: false,
            has_sent_code: false,
            is_owner_stopping: false,
        })
    }

    #[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
    pub fn outcome_for_test(&self) -> Option<ViewerOutcome> {
        self.ended.filter(|_| self.stopped)
    }

    /// Whether the owner bound an attempt to this request. Until it has, there is no session
    /// whose cleanup could be unconfirmed, and a dead channel is a plain failure to start.
    pub fn has_attempt(&self) -> bool {
        self.key.is_some()
    }

    /// Whether the attempt that ended did so because the host turned the pairing code down.
    /// The owner reports that just before the end, which by itself only says the connection
    /// was lost.
    pub fn was_pairing_refused(&self) -> bool {
        self.was_pairing_refused
    }

    pub fn poll(&mut self) -> io::Result<Option<ViewerEvent>> {
        if self.stopping && !self.stopped {
            if let Some(outcome) = self.ended {
                self.stopped = true;
                if self.watch.is_none() {
                    self.connection.close();
                }
                return Ok(Some(ViewerEvent::Stopped(outcome)));
            }
        }
        if let Some(watch) = self.watch {
            if self.watch_renewed.elapsed() >= Duration::from_secs(1) {
                self.connection
                    .send(&Command::DiscoverPoll { watch }, &mut || Ok(()))?;
                self.watch_renewed = Instant::now();
            }
        }
        if let Some(key) = self.key {
            if !self.stopping {
                renew(
                    &mut self.connection,
                    key,
                    &mut self.renewed,
                    &mut self.sequence,
                    &mut || Ok(()),
                )?;
            }
        }
        let Some(event) = self.connection.poll()? else {
            return Ok(None);
        };
        match event {
            Event::DiscoverySnapshot { watch, .. } if Some(watch) == self.watch => Ok(None),
            Event::NeedCode {
                attempt,
                prompt,
                expires_in_ms,
            } if Some(attempt) == self.key && self.prompt.is_none() && expires_in_ms <= 120_000 => {
                let expires = Instant::now() + Duration::from_millis(expires_in_ms);
                self.prompt = Some((prompt, expires));
                Ok(Some(ViewerEvent::NeedCode { expires }))
            }
            Event::Bound { owner, attempt }
                if self.key.is_none()
                    && owner == self.connection.owner
                    && attempt.owner == owner
                    && attempt.request == self.request
                    && self
                        .prior
                        .is_none_or(|prior| attempt.number.get() > prior.number.get()) =>
            {
                self.key = Some(attempt);
                if self.stopping {
                    self.connection
                        .send(&Command::Cancel { attempt }, &mut || Ok(()))?;
                }
                Ok(Some(ViewerEvent::Bound))
            }
            Event::Progress { attempt, phase }
                if Some(attempt) == self.key && self.ended.is_none() =>
            {
                {
                    self.is_owner_stopping |= phase == AttemptPhase::Stopping;
                }
                match phase {
                    AttemptPhase::Connecting if self.has_sent_code => {
                        self.has_sent_code = false;
                        Ok(Some(ViewerEvent::CodeAccepted))
                    }
                    AttemptPhase::Negotiating if !self.opened => {
                        self.opened = true;
                        Ok(Some(ViewerEvent::Opened))
                    }
                    AttemptPhase::Active if !self.connected => {
                        self.connected = true;
                        Ok(Some(ViewerEvent::Connected))
                    }
                    _ => Ok(Some(ViewerEvent::Phase(phase))),
                }
            }
            Event::Ended { attempt, outcome }
                if Some(attempt) == self.key && self.ended.is_none() =>
            {
                self.ended = Some(outcome);
                if outcome == ViewerOutcome::IntentionalDisconnect {
                    self.stopping = true;
                }
                Ok(Some(ViewerEvent::Ended(outcome)))
            }
            Event::Error {
                code:
                    wire::ErrorCode::Expired | wire::ErrorCode::Unavailable | wire::ErrorCode::Busy,
            } if self.key.is_none() => {
                self.ended = Some(ViewerOutcome::Fatal);
                self.stopping = true;
                self.stopped = true;
                Ok(Some(ViewerEvent::Rejected))
            }
            Event::Error { code } if self.key.is_none() => Err(owner_error(code)),
            Event::Error { code } => Ok(self.failure(code)),
            Event::Step { attempt, step } => Ok(self.step(attempt, step)),
            _ => Err(invalid("Invalid managed viewer response.")),
        }
    }

    /// A step the owner reported. One for another attempt than the bound one, for one that
    /// has ended, or with a name this build does not know is passed over: steps are best
    /// effort, and none is a reason to end a viewer.
    fn step(&self, attempt: AttemptKey, step: wire::AttemptStep) -> Option<ViewerEvent> {
        let is_current = Some(attempt) == self.key && self.ended.is_none();
        let is_named = step != wire::AttemptStep::Unknown;
        (is_current && is_named).then_some(ViewerEvent::Step(step))
    }

    /// An owner error on a bound attempt: the reason for the end that follows. Once the owner
    /// reported the attempt as stopping, or ended it, an error may instead answer what this
    /// side sent before it knew, such as a pairing code, so it is not passed on as the
    /// reason. A refused pairing code is remembered either way.
    fn failure(&mut self, code: wire::ErrorCode) -> Option<ViewerEvent> {
        self.was_pairing_refused |= code == wire::ErrorCode::PairingFailed;
        let is_ending = self.is_owner_stopping || self.ended.is_some();
        (!is_ending).then_some(ViewerEvent::Failure(code))
    }

    pub fn supply_code(&mut self, code: wire::PairingCode) -> io::Result<()> {
        let (prompt, expires) = self
            .prompt
            .take()
            .ok_or_else(|| invalid("No pairing prompt is active."))?;
        if Instant::now() >= expires {
            return Err(invalid("The pairing prompt expired."));
        }
        let attempt = self
            .key
            .ok_or_else(|| invalid("No managed attempt is active."))?;
        self.connection.send(
            &Command::Code {
                attempt,
                prompt,
                code,
            },
            &mut || Ok(()),
        )?;
        {
            self.has_sent_code = true;
        }
        Ok(())
    }

    pub fn retry(&mut self) -> io::Result<()> {
        if self.ended.is_none()
            || self.ended == Some(ViewerOutcome::CleanupUncertain)
            || self.stopping
        {
            return Err(invalid("Viewer retry out of order."));
        }
        let attempt = self
            .key
            .ok_or_else(|| invalid("Missing prior viewer attempt."))?;
        self.connection
            .send(&Command::Retry { attempt }, &mut || Ok(()))?;
        self.prior = self.key.take();
        {
            self.was_pairing_refused = false;
            self.has_sent_code = false;
            self.is_owner_stopping = false;
        }
        self.ended = None;
        self.opened = false;
        self.connected = false;
        Ok(())
    }

    pub fn stop(&mut self) -> io::Result<()> {
        if !self.stopping {
            self.stopping = true;
            if self.ended.is_none() {
                if let Some(attempt) = self.key {
                    self.connection
                        .send(&Command::Cancel { attempt }, &mut || Ok(()))?;
                }
            }
        }
        Ok(())
    }
}
/// The deadlines a managed session runs under, shared by the listener and the terminal
/// interface.
pub mod policy {
    use std::time::Duration;

    /// From sending the request (or a retry or a code) until the desktop must be opening.
    pub const OPENING_DEADLINE: Duration = Duration::from_secs(15);
    /// How long a stopping viewer may take to confirm its cleanup.
    pub const DRAIN_DEADLINE: Duration = Duration::from_secs(20);
    pub const RECOVERY_WINDOW: Duration = Duration::from_secs(30);
    pub const MAX_RETRIES: u8 = 3;
    pub const RETRY_DELAY: Duration = Duration::from_secs(1);
    /// How long `rdx join` gives a join to reach the viewer. A join the interface opens in a
    /// window of its own keeps to the same limit.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub const DIRECT_STARTUP_DEADLINE: Duration = Duration::from_secs(180);
}

/// What a person is told about how a managed session ended, shared by the listener and the
/// terminal interface so the two cannot drift.
pub mod messages {
    /// What `rdx join` prints before it verifies, installs and starts the viewer.
    pub const PREPARING: &str = "Preparing the viewer…";
    /// What `rdx join` prints once the viewer has taken the session over. Recording and driver
    /// fixtures match this exact line.
    pub const HANDED_OFF: &str = "Desktop displayed. The viewer now owns this session.";
    pub const CLEANUP_UNCONFIRMED: &str = "Viewer cleanup is unconfirmed.";
    pub const HOST_UNAVAILABLE: &str = "The selected host is no longer available.";
    pub const CONNECTION_FAILED: &str = "The connection failed.";
    pub const HOST_ENDED: &str = "The host ended the session.";
    pub const DESKTOP_DISPLAYED: &str = "Remote desktop displayed.";
    pub const CONNECTION_RESTORED: &str = "Connection restored.";
    pub const PAIRING_FAILED: &str = rdx_words::PAIRING_FAILED;

    pub fn reconnecting(ever_displayed: bool) -> &'static str {
        if ever_displayed {
            "Connection lost. Reconnecting to the same hosting instance…"
        } else {
            "Connection did not open. Retrying the same hosting instance…"
        }
    }

    pub fn recovery_failed(ever_displayed: bool) -> &'static str {
        if ever_displayed {
            "Recovery did not complete within its retry budget."
        } else {
            "Could not establish a remote desktop connection."
        }
    }
}

/// Recording and driver fixtures match this exact line, so the hint goes on the line before it.
const CODE_PROMPT: &str = "Type the eight-character code shown by the host:";
const CODE_SOURCE_HINT: &str = "The code is shown by 'rdx host' on the other computer. No code showing? Run 'rdx host up' there; it shows a new code or says how to get one.";

fn write_code_prompt(output: &mut impl Write) -> io::Result<()> {
    writeln!(output, "{CODE_SOURCE_HINT}")?;
    writeln!(output, "{CODE_PROMPT}")?;
    output.flush()
}

#[cfg(all(
    test,
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
mod app_choice_tests {
    use super::*;

    /// What a join is told to do where the app this CLI pins cannot be launched.
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(target_os = "windows", target_arch = "x86_64")
    ))]
    const FIX: &str = "Run rdx update; the next join installs the RDX app the new rdx pins.";

    /// What `rdx join` says of a host that offers no Direct session.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn no_direct(machine: &str) -> String {
        format!(
            "This host does not offer Direct sessions. A host offers them when RDX on it is up \
             to date (rdx update {machine}) and it has an H.264 encoder; a Linux host built from \
             source also needs the linux-direct-session feature."
        )
    }

    #[test]
    fn direct_unavailable_is_not_an_access_refusal() {
        assert!(!refusal::may_be_refusal(wire::ErrorCode::DirectUnavailable));
    }

    /// A join is the RDX app: a lookup that finds none refuses it, saying what to do.
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(target_os = "windows", target_arch = "x86_64")
    ))]
    #[test]
    fn a_join_is_the_app_or_a_refusal_that_says_what_to_do() {
        use crate::component::AppLookupError;
        // Every build that has the app: development, and a release CLI whose pins name it.
        if !crate::component::has_app() {
            return;
        }
        let absent = "The native RDX app is not installed and verified for this CLI.";
        let mismatch = "RDX app: the installed tree does not verify.";
        let no_pin = "This CLI build pins no RDX app.";
        // How the lookup marks what it found.
        type Mark = fn(io::Error) -> AppLookupError;
        let cases: [(Mark, &str, &str); 3] = [
            (AppLookupError::Absent, "app absent", absent),
            (AppLookupError::Mismatch, mismatch, mismatch),
            (AppLookupError::InvalidPin, no_pin, no_pin),
        ];
        for (mark, source, said) in &cases {
            let error = io::Error::from(mark(io::Error::other(*source)));
            let refused = require_app(|| Err::<(), _>(error));
            assert_eq!(refused.unwrap_err().to_string(), format!("{said} {FIX}"));
        }
        // A failure the lookup did not mark refuses with its own words.
        let unmarked = || Err::<(), _>(io::Error::other("unmarked I/O"));
        assert_eq!(
            require_app(unmarked).unwrap_err().to_string(),
            "unmarked I/O"
        );
        let found = || Ok(std::path::PathBuf::from("verified.app"));
        assert!(require_app(found).is_ok());
    }

    /// A build without the app (a release CLI whose pins name none, and every Windows and
    /// Linux release CLI) never looks it up, and says where the app is had.
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(target_os = "windows", target_arch = "x86_64")
    ))]
    #[test]
    fn a_build_without_the_app_refuses_a_join_without_looking_it_up() {
        let unasked = || -> io::Result<()> { panic!("the app was looked up") };
        assert_eq!(
            check_app(false, unasked).unwrap_err().to_string(),
            "The native RDX app is unavailable on this channel. Install a development build of \
             rdx to join with it."
        );
    }

    /// A Windows or Linux CLI built without the app's pin can never launch the app, and a join
    /// is refused with that.
    #[cfg(any(
        all(target_os = "windows", not(feature = "windows-app-catalog")),
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64"),
            not(feature = "linux-app-catalog"),
            // The rdx bundled with the app has the app it ships in.
            not(feature = "in-app")
        )
    ))]
    #[test]
    fn a_cli_without_the_app_pin_refuses_a_join() {
        if rdx_control::CHANNEL != "development" {
            return;
        }
        let refused = require_app(crate::component::app_available);
        assert_eq!(
            refused.unwrap_err().to_string(),
            format!("This CLI build pins no RDX app. {FIX}")
        );
    }

    /// A host that offers no Direct session ends the join with what gives a host Direct
    /// sessions, the host named as `rdx update` takes it.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_host_without_direct_sessions_ends_the_join_with_how_to_update_it() {
        struct NoopFront;
        impl JoinFront for NoopFront {
            fn check(&mut self) -> io::Result<()> {
                Ok(())
            }
            fn begin_code(&mut self) -> io::Result<()> {
                Ok(())
            }
            fn poll_code(&mut self) -> io::Result<Option<wire::PairingCode>> {
                Ok(None)
            }
            fn end_code(&mut self) {}
            fn launching(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut terminal = NoopFront;
        let route = SocketAddr::new(Ipv4Addr::new(192, 0, 2, 20).into(), 49379);
        let machine = Machine::Lan { route, saved: None };
        let code = wire::ErrorCode::DirectUnavailable;
        let version = Some((&machine, "192.0.2.20"));
        let error = join_failure(code, None, None, None, version, &mut terminal);
        assert_eq!(error.to_string(), no_direct("192.0.2.20"));
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;
    use rdx_session::{PublicAddress, PublicTarget};
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn code_prompt_says_where_the_code_comes_from_and_ends_with_the_prompt_line() {
        let mut output = Vec::new();
        write_code_prompt(&mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("'rdx host' on the other computer"));
        assert!(lines[0]
            .contains("Run 'rdx host up' there; it shows a new code or says how to get one."));
        assert_eq!(lines[1], CODE_PROMPT);
    }

    /// A failed connection ends with its next step only where nothing specific follows its
    /// reason: what asking the host found and what the local Tailscale shows each bring their
    /// own, and the general one never comes before them. Any other code is its words.
    #[test]
    fn a_failed_connection_ends_with_its_next_step_only_where_nothing_follows_its_reason() {
        use wire::ErrorCode::{Busy, ConnectionFailed};
        let reason = owner_reason(ConnectionFailed);
        assert_eq!(reason, rdx_words::CONNECTION_FAILED_REASON);
        let next_step = rdx_words::CONNECTION_FAILED
            .strip_prefix(rdx_words::CONNECTION_FAILED_REASON)
            .unwrap()
            .trim();
        assert!(!next_step.is_empty());

        let alone = closing(ConnectionFailed, &reason, &[]);
        assert_eq!(alone, rdx_words::CONNECTION_FAILED);

        let lines = ["Tailscale is stopped on this computer.".to_owned()];
        let caused = closing(ConnectionFailed, &reason, &lines);
        assert_eq!(caused, format!("{reason} {}", lines[0]));

        let found = rdx_words::join::answers_now(&reason, "studio");
        let answered = closing(ConnectionFailed, &found, &[]);
        assert_eq!(answered, found);
        assert!(answered.starts_with(&reason));

        for said in [&caused, &answered] {
            assert!(!said.contains(next_step), "{said}");
        }
        let busy = owner_reason(Busy);
        assert_eq!(closing(Busy, &busy, &[]), owner_error(Busy).to_string());
        assert_eq!(reason_before_more(rdx_words::CONNECTION_FAILED), reason);
        assert_eq!(reason_before_more(&busy), busy);
    }

    /// A read of this computer's own Tailscale node that gave no answer, for a test that
    /// is about no computer of its own. Nothing here asks the test machine's Tailscale.
    pub(super) fn unread() -> std::future::Ready<Option<rdx_session::SelfDevice>> {
        std::future::ready(None)
    }

    #[test]
    fn direct_literals_normalize_both_families_without_daemon_resolution() {
        let v4 = Ipv4Addr::new(100, 64, 0, 1);
        let v6 = Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1);
        for input in [v4.to_string(), v6.to_string(), format!("[{v6}]")] {
            let target = target(&input, &[], unread()).unwrap();
            assert!(target.expected_node().is_none());
            let wire = wire_target(target);
            wire.validate().unwrap();
        }
        for input in [
            "https://studio.example.invalid",
            "studio:49379",
            "[2001:db8::1]",
            "studio%zone",
            "studio..",
            "studio/path",
        ] {
            assert!(target(input, &[], unread()).is_err(), "{input}");
        }
    }

    /// This computer is on two networks and in Tailscale. A target typed for it, by any of
    /// its addresses, is answered with the one line by `rdx join` and by `rdx host status`,
    /// and no target is made for anything to connect to. The computer at the next address
    /// is a target as before.
    #[test]
    fn a_typed_target_that_is_this_computer_is_refused_and_no_target_is_made_of_it() {
        let lan = [21, 22].map(|last| IpAddr::from(Ipv4Addr::new(10, 0, 0, last)));
        let tail = [
            IpAddr::from(Ipv4Addr::new(100, 64, 0, 1)),
            IpAddr::from(Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1)),
        ];
        let this = || {
            let addresses = tail.to_vec();
            let name = "synthetic-host".into();
            std::future::ready(Some(rdx_session::SelfDevice { name, addresses }))
        };
        for own in lan.iter().chain(&tail) {
            let bare = own.to_string();
            let with_port = SocketAddr::new(*own, rdx_control::PUBLIC_PORT).to_string();
            for typed in [&bare, &with_port] {
                let refused = join_target(typed, &lan, this()).unwrap_err();
                assert_eq!(refused.to_string(), this_computer::REFUSAL, "{typed}");
            }
            let refused = target(&bare, &lan, this()).unwrap_err();
            assert_eq!(refused.to_string(), this_computer::REFUSAL, "{bare}");
            // `rdx host status` tells it from any other error, and prints this computer's
            // own host in its place.
            assert!(is_this_computer(&refused), "{bare}");
        }
        let neighbour = Ipv4Addr::new(10, 0, 0, 40).to_string();
        let joined = join_target(&neighbour, &lan, this()).unwrap();
        assert!(matches!(joined.target, wire::Target::Lan { .. }));
        let peer = Ipv4Addr::new(100, 64, 0, 2).to_string();
        let joined = join_target(&peer, &lan, this()).unwrap();
        assert!(matches!(joined.target, wire::Target::Tailscale { .. }));
        assert!(target(&peer, &lan, this()).is_ok());
        let unknown = target("studio%zone", &lan, this()).unwrap_err();
        assert!(!is_this_computer(&unknown));
    }

    /// `rdx host status <target>` with this computer as the target prints what its own host
    /// is doing, where `rdx join` refuses, and asks no host over the network. The run here
    /// is an isolated one, which reads no host either and says so. A target that cannot be
    /// found is the error it always was.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn host_status_of_this_computer_prints_its_own_host_in_place_of_the_refusal() {
        let own = IpAddr::from(Ipv4Addr::new(10, 0, 0, 21));
        let mut output = Vec::new();
        let found = target(&own.to_string(), &[own], unread());
        status_of(found, true, &mut output).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "The running host and its sign-in startup are not read while RDX_STATE_DIR is set.\n"
        );

        let mut output = Vec::new();
        let unknown = target("studio%zone", &[own], unread());
        let error = status_of(unknown, true, &mut output).unwrap_err();
        assert!(!is_this_computer(&error) && output.is_empty());
    }

    /// A sentence about the host of a failed join calls it, and tells `rdx update` to reach it,
    /// by what was typed for it: a saved host's id before a name, and the address when
    /// neither was typed. Only an address on this network or on Tailscale is ever said.
    #[test]
    fn a_failed_joins_host_is_called_by_what_was_typed_and_else_by_its_address() {
        let lan = Machine::Lan {
            route: "192.0.2.20:49379".parse().unwrap(),
            saved: None,
        };
        assert_eq!(update_word(&lan, None, None), "192.0.2.20");
        assert_eq!(update_word(&lan, Some("studio"), None), "studio");
        assert_eq!(
            update_word(&lan, Some("studio"), Some("a1b2c3d4e5f6")),
            "a1b2c3d4e5f6"
        );
        let ip = Ipv4Addr::new(100, 64, 0, 7);
        let address = PublicAddress::from_ip(ip.into()).unwrap();
        let target = PublicTarget::selected(vec![address], "synthetic-node".into()).unwrap();
        let tailscale = Machine::Tailscale(target);
        assert_eq!(update_word(&tailscale, None, None), ip.to_string());
    }

    #[test]
    fn named_selection_crosses_handoff_without_fabricated_host_lifetime() {
        let addresses = vec![
            PublicAddress::from_ip(Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1).into())
                .unwrap(),
            PublicAddress::from_ip(Ipv4Addr::new(100, 64, 0, 1).into()).unwrap(),
        ];
        let wire = wire_target(PublicTarget::selected(addresses, "synthetic-node".into()).unwrap());
        wire.validate().unwrap();
        let value = serde_json::to_value(wire).unwrap();
        assert_eq!(value["kind"], "selected");
        assert_eq!(value["node"], "synthetic-node");
        assert_eq!(value["endpoints"].as_array().unwrap().len(), 2);
        assert!(value.get("instance").is_none());
        assert!(value.get("attempt").is_none());
    }
}

#[cfg(all(
    test,
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
mod managed_open_tests {
    use super::*;

    fn host() -> rdx_session::HostIdentity {
        rdx_session::HostIdentity {
            node: "synthetic-node".into(),
            instance: "a".repeat(64).parse().unwrap(),
        }
    }

    #[test]
    fn every_managed_open_a_caller_can_build_is_accepted_by_the_owner_wire() {
        let request = RequestId::from_bytes([1; 32]);
        let watch = WatchId::from_bytes([2; 32]);
        // The owner only accepts Tailscale addresses for a Tailscale open.
        let address = SocketAddr::new(Ipv4Addr::new(100, 64, 0, 1).into(), 49379);
        for target in [
            ManagedTarget::Tailscale {
                address,
                host: host(),
            },
            ManagedTarget::Observed(SelectionId::from_bytes([3; 32])),
            ManagedTarget::SavedLan {
                route: SocketAddr::new(Ipv4Addr::new(10, 0, 0, 7).into(), 49379),
                handle: [4; 16],
                instance: "b".repeat(64).parse().unwrap(),
            },
        ] {
            let command = managed_command(target, request, watch);
            command.validate().unwrap();
            // The listener's watch never asked for steps, and an older owner ends the
            // connection of an open that does.
            assert!(!matches!(
                command,
                Command::Open {
                    detail: Some(_),
                    ..
                }
            ));
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod transfer_tests {
    use super::*;
    use std::{
        fs,
        os::unix::{
            fs::{DirBuilderExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
        thread,
    };

    #[test]
    fn lost_release_ack_queries_the_exact_receipt_without_opening_another_session() {
        for restarted in [false, true] {
            let directory = std::path::PathBuf::from(format!(
                "/tmp/rdx-receipt-{}",
                &rdx_control::nonce().unwrap()[..16]
            ));
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&directory)
                .unwrap();
            let path = directory.join("owner.sock");
            let listener = UnixListener::bind(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            let owner = OwnerInstance::from_bytes([1; 32]);
            let attempt: AttemptKey = serde_json::from_value(
                serde_json::json!({"owner":"01".repeat(32),"request":"02".repeat(32),"number":1}),
            )
            .unwrap();
            let key = TransferKey {
                owner,
                attempt,
                transfer: rdx_control::client_owner::TransferId::from_bytes([3; 32]),
            };
            let (client, mut peer) = UnixStream::pair().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut connection = Connection::for_test(client, owner, path.clone());
            let server = thread::spawn(move || {
                assert!(
                    matches!(wire::read_terminal_command(&mut peer).unwrap(), Command::Release { attempt: actual, transfer } if actual == key.attempt && transfer == key.transfer)
                );
                drop(peer);
                let (mut query, _) = listener.accept().unwrap();
                query
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                wire::write_terminal_event(
                    &mut query,
                    &Event::Hello {
                        owner: if restarted {
                            OwnerInstance::from_bytes([9; 32])
                        } else {
                            owner
                        },
                    },
                )
                .unwrap();
                if restarted {
                    assert_eq!(
                        wire::read_terminal_command(&mut query)
                            .err()
                            .unwrap()
                            .kind(),
                        io::ErrorKind::UnexpectedEof
                    );
                } else {
                    let Command::ResultQuery { key: actual, token } =
                        wire::read_terminal_command(&mut query).unwrap()
                    else {
                        panic!("receipt query became a mutating request");
                    };
                    assert_eq!(actual, key);
                    assert_eq!(token.as_bytes(), &[4; 32]);
                    wire::write_terminal_event(
                        &mut query,
                        &Event::TransferResult {
                            key,
                            result: HistoricalResult::Committed,
                        },
                    )
                    .unwrap();
                }
            });
            let result = release(
                &mut connection,
                key,
                ResultToken::parse(&[4; 32]).unwrap(),
                &mut || Ok(()),
            );
            assert_eq!(result.is_ok(), !restarted);
            server.join().unwrap();
            fs::remove_file(path).unwrap();
            fs::remove_dir(directory).unwrap();
        }
    }

    /// The app bridge's join of a saved host, handed over on a connection whose other end
    /// `owner` plays as the viewer owner: it is given the end of the connection, the attempt
    /// the owner bound to the join's open, and the owner's incarnation. Returns how the join
    /// ended, read as the bridge reads it, once the owner side is done.
    fn bridge_join(
        stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
        owner: impl FnOnce(&mut UnixStream, AttemptKey, OwnerInstance) + Send + 'static,
    ) -> Result<(), JoinFailure> {
        let mut control = rdx_control::client_owner::Owner::new().unwrap();
        let incarnation = control.incarnation();
        let (client, mut server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let path = std::path::PathBuf::from("/unused-synthetic-owner");
        let connection = Connection::for_test(client, incarnation, path);
        let owner_side = thread::spawn(move || {
            let Command::Open { request, .. } = wire::read_terminal_command(&mut server).unwrap()
            else {
                panic!("the join sent no open");
            };
            let now = Instant::now();
            let terminal = control.accept_terminal(now).unwrap();
            let attempt = control.open(terminal, request, RequestMode::Direct, now);
            let attempt = attempt.unwrap();
            let bound = Event::Bound {
                owner: incarnation,
                attempt,
            };
            wire::write_terminal_event(&mut server, &bound).unwrap();
            owner(&mut server, attempt, incarnation);
            server
        });
        let joined = saved_host_joined();
        let mut said = Vec::new();
        let mut front = test_bridge_front(stop, &mut said);
        let showing = Showing::default();
        let ended = hand_over(connection, joined, showing, &mut front, &mut io::sink());
        drop(front);
        drop(owner_side.join().unwrap());
        // The session half writes nothing of its own: the launch was said before it.
        assert!(said.is_empty(), "{}", String::from_utf8_lossy(&said));
        ended.map_err(|error| failure_kind(&error))
    }

    /// Minimal `JoinFront` mirroring the bridge's behavior for scripted-owner tests.
    fn test_bridge_front<'a, W: Write>(
        stop: &'a std::sync::atomic::AtomicBool,
        output: &'a mut W,
    ) -> impl JoinFront + 'a {
        struct Bridge<'a, W: Write> {
            stop: &'a std::sync::atomic::AtomicBool,
            output: &'a mut W,
        }
        impl<W: Write> JoinFront for Bridge<'_, W> {
            fn check(&mut self) -> io::Result<()> {
                if self.stop.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(failed_as(
                        io::ErrorKind::Interrupted,
                        JoinFailure::Canceled,
                        "The app closed the join.",
                    ));
                }
                Ok(())
            }
            fn begin_code(&mut self) -> io::Result<()> {
                Err(failed_as(
                    io::ErrorKind::InvalidData,
                    JoinFailure::NeedsPairing,
                    "The host asks for a pairing code, which the bridge does not prompt for.",
                ))
            }
            fn poll_code(&mut self) -> io::Result<Option<wire::PairingCode>> {
                Err(failed_as(
                    io::ErrorKind::InvalidData,
                    JoinFailure::Other,
                    "No pairing code prompt is active.",
                ))
            }
            fn end_code(&mut self) {}
            fn launching(&mut self) -> io::Result<()> {
                writeln!(self.output, "launching")
            }
        }
        Bridge { stop, output }
    }

    /// A saved host as the bridge joins it by its pairing's id: at its saved address on this
    /// network, pinned to that pairing.
    fn saved_host_joined() -> Joined {
        let route = SocketAddr::new(Ipv4Addr::new(10, 0, 0, 20).into(), rdx_control::PUBLIC_PORT);
        Joined {
            target: wire::Target::Lan {
                route: route.to_string(),
                saved: Some([7; 16]),
                expected_instance: None,
            },
            host: None,
            name: None,
            saved_id: Some("0f0f0f0f0f0f".into()),
        }
    }

    /// The next command the join sends that is not the renewal of its attempt, which it
    /// sends every second whatever else it does.
    fn next_command(server: &mut UnixStream) -> Command {
        loop {
            match wire::read_terminal_command(server).unwrap() {
                Command::Renew { .. } => continue,
                command => return command,
            }
        }
    }

    /// The owner, asked to cancel `attempt`, ends it as `outcome`.
    fn ends_on_cancel(server: &mut UnixStream, attempt: AttemptKey, outcome: ViewerOutcome) {
        let cancel = next_command(server);
        assert!(
            matches!(cancel, Command::Cancel { attempt: actual } if actual == attempt),
            "the join did not cancel its attempt"
        );
        wire::write_terminal_event(server, &Event::Ended { attempt, outcome }).unwrap();
    }

    fn not_stopped() -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        std::sync::Arc::default()
    }

    /// The bridge has nobody to type a code: a host that asks for one fails the join as one
    /// that needs pairing, and the attempt the owner bound is cancelled and waited for first.
    /// Where the owner cannot say that attempt ended cleanly, the app may own a session, and
    /// the join says so instead.
    #[test]
    fn a_code_the_bridge_is_asked_for_ends_the_join_after_its_attempt_is_cancelled() {
        for (outcome, kind) in [
            (
                ViewerOutcome::IntentionalDisconnect,
                JoinFailure::NeedsPairing,
            ),
            (ViewerOutcome::CleanupUncertain, JoinFailure::Unconfirmed),
        ] {
            let ended = bridge_join(&not_stopped(), move |server, attempt, _| {
                let asked = Event::NeedCode {
                    attempt,
                    prompt: PromptId::from_bytes([9; 32]),
                    expires_in_ms: 60_000,
                };
                wire::write_terminal_event(server, &asked).unwrap();
                ends_on_cancel(server, attempt, outcome);
            });
            assert_eq!(ended, Err(kind), "{outcome:?}");
        }
    }

    /// A join the app let go of before the owner bound an attempt cancels nothing, since there
    /// is nothing of it to cancel; one let go of after cancels its attempt and waits for its end.
    #[test]
    fn a_closed_input_cancels_the_join_and_a_bound_attempt_with_it() {
        let stop = not_stopped();
        stop.store(true, std::sync::atomic::Ordering::Release);
        let (client, mut server) = UnixStream::pair().unwrap();
        let owner = OwnerInstance::from_bytes([1; 32]);
        let connection = Connection::for_test(client, owner, "/unused-synthetic-owner".into());
        let joined = saved_host_joined();
        let mut said = Vec::new();
        let mut front = test_bridge_front(&stop, &mut said);
        let ended = hand_over(
            connection,
            joined,
            Showing::default(),
            &mut front,
            &mut io::sink(),
        );
        assert_eq!(
            ended.map_err(|e| failure_kind(&e)),
            Err(JoinFailure::Canceled)
        );
        // The join closed its end having sent no open, and no cancel.
        let mut rest = Vec::new();
        io::Read::read_to_end(&mut server, &mut rest).unwrap();
        assert!(rest.is_empty(), "the join sent {} bytes", rest.len());

        let stop = not_stopped();
        let let_go = std::sync::Arc::clone(&stop);
        let ended = bridge_join(&stop, move |server, attempt, _| {
            // A renewal says the join holds the bound attempt; only then does the app let go.
            let renewed = wire::read_terminal_command(server).unwrap();
            assert!(matches!(renewed, Command::Renew { .. }), "no renewal");
            let_go.store(true, std::sync::atomic::Ordering::Release);
            ends_on_cancel(server, attempt, ViewerOutcome::IntentionalDisconnect);
        });
        assert_eq!(ended, Err(JoinFailure::Canceled));
    }

    /// Legitimate in-flight events (`NeedCode`, `ReadyToTransfer`, `Step`) buffered by the
    /// owner before it sees `Command::Cancel` are drained cleanly until `Event::Ended`, instead
    /// of falsely reporting `JoinFailure::Unconfirmed`; an unrelated event still fails as
    /// unconfirmed.
    #[test]
    fn cancellation_drains_in_flight_attempt_events_before_ended() {
        let stop = not_stopped();
        let let_go = std::sync::Arc::clone(&stop);
        let ended = bridge_join(&stop, move |server, attempt, owner| {
            let renewed = wire::read_terminal_command(server).unwrap();
            assert!(matches!(renewed, Command::Renew { .. }), "no renewal");
            let_go.store(true, std::sync::atomic::Ordering::Release);
            let cancel = next_command(server);
            assert!(
                matches!(cancel, Command::Cancel { attempt: actual } if actual == attempt),
                "the join did not cancel its attempt"
            );
            let key = TransferKey {
                owner,
                attempt,
                transfer: rdx_control::client_owner::TransferId::from_bytes([5; 32]),
            };
            for event in [
                Event::Step {
                    attempt,
                    step: wire::AttemptStep::CheckingStatus,
                },
                Event::NeedCode {
                    attempt,
                    prompt: PromptId::from_bytes([8; 32]),
                    expires_in_ms: 60_000,
                },
                Event::ReadyToTransfer {
                    key,
                    token: ResultToken::parse(&[6; 32]).unwrap(),
                    release_in_ms: 1_000,
                },
                Event::Ended {
                    attempt,
                    outcome: ViewerOutcome::IntentionalDisconnect,
                },
            ] {
                wire::write_terminal_event(server, &event).unwrap();
            }
        });
        assert_eq!(ended, Err(JoinFailure::Canceled));

        // An unexpected event for another owner/attempt still reports cleanup unconfirmed.
        let stop = not_stopped();
        let let_go = std::sync::Arc::clone(&stop);
        let ended = bridge_join(&stop, move |server, attempt, _| {
            let renewed = wire::read_terminal_command(server).unwrap();
            assert!(matches!(renewed, Command::Renew { .. }), "no renewal");
            let_go.store(true, std::sync::atomic::Ordering::Release);
            let cancel = next_command(server);
            assert!(matches!(cancel, Command::Cancel { attempt: actual } if actual == attempt));
            let wrong_owner = OwnerInstance::from_bytes([9; 32]);
            let wrong_attempt = AttemptKey {
                owner: wrong_owner,
                ..attempt
            };
            let wrong_key = TransferKey {
                owner: wrong_owner,
                attempt: wrong_attempt,
                transfer: rdx_control::client_owner::TransferId::from_bytes([5; 32]),
            };
            let unexpected = Event::ReadyToTransfer {
                key: wrong_key,
                token: ResultToken::parse(&[6; 32]).unwrap(),
                release_in_ms: 1_000,
            };
            wire::write_terminal_event(server, &unexpected).unwrap();
        });
        assert_eq!(ended, Err(JoinFailure::Unconfirmed));
    }

    /// The owner that takes the session and confirms the release hands it over.
    #[test]
    fn a_confirmed_release_hands_the_bridges_join_over() {
        let ended = bridge_join(&not_stopped(), |server, attempt, owner| {
            let key = TransferKey {
                owner,
                attempt,
                transfer: rdx_control::client_owner::TransferId::from_bytes([3; 32]),
            };
            let ready = Event::ReadyToTransfer {
                key,
                token: ResultToken::parse(&[4; 32]).unwrap(),
                release_in_ms: 1_000,
            };
            wire::write_terminal_event(server, &ready).unwrap();
            let release = next_command(server);
            assert!(
                matches!(release, Command::Release { attempt: a, transfer: t } if a == key.attempt && t == key.transfer),
                "the join did not release the transfer it was offered"
            );
            wire::write_terminal_event(server, &Event::Transferred { key }).unwrap();
        });
        assert_eq!(ended, Ok(()));
    }

    /// What `rdx join` makes of `value` on a computer that has none of the addresses typed
    /// here. The test machine's interfaces and its Tailscale are not read.
    fn joined(value: &str) -> io::Result<Joined> {
        join_target(value, &[], super::target_tests::unread())
    }

    #[test]
    fn an_id_join_is_pinned_to_its_pairing_and_an_address_join_is_not() {
        const ID: &str = "0f0f0f0f0f0f";
        let neighbour = Ipv4Addr::new(10, 0, 0, 40);
        let by_id = Typed {
            value: neighbour.to_string(),
            saved: Some(SavedHost {
                id: ID.into(),
                handle: [7; 16],
            }),
        };
        let joined = joined_for(by_id, &[], super::target_tests::unread()).unwrap();
        let route = SocketAddr::new(neighbour.into(), rdx_control::PUBLIC_PORT).to_string();
        match joined.target {
            // The owner connects with this pairing and no other, whichever saved pairing
            // answers at the route.
            wire::Target::Lan {
                route: sent,
                saved,
                expected_instance: None,
            } => assert_eq!((sent, saved), (route, Some([7; 16]))),
            other => panic!("{other:?}"),
        }
        assert_eq!(joined.saved_id.as_deref(), Some(ID));

        let by_address = Typed {
            value: neighbour.to_string(),
            saved: None,
        };
        let joined = joined_for(by_address, &[], super::target_tests::unread()).unwrap();
        assert!(matches!(
            joined.target,
            wire::Target::Lan { saved: None, .. }
        ));
        assert_eq!(joined.saved_id, None);
    }

    #[test]
    fn a_host_that_is_not_the_pairing_of_an_id_is_told_in_words_naming_it() {
        use wire::ErrorCode::*;
        let said = saved_host_failure(AuthenticationFailed, Some("0f0f0f0f0f0f")).unwrap();
        let said = said.to_string();
        assert!(
            said.contains("0f0f0f0f0f0f") && said.contains("rdx devices"),
            "{said}"
        );
        // Only a failed authentication is that; any other end keeps the owner's words, and a
        // join by address has no pairing to name.
        assert!(saved_host_failure(ConnectionFailed, Some("0f0f0f0f0f0f")).is_none());
        assert!(saved_host_failure(AuthenticationFailed, None).is_none());
    }

    #[test]
    fn private_lan_target_requires_pairing_and_tailscale_remains_distinct() {
        let ip = Ipv4Addr::new(192, 168, 10, 20);
        let lan = joined(&ip.to_string()).unwrap();
        assert!(matches!(
            lan.target,
            wire::Target::Lan {
                saved: None,
                expected_instance: None,
                ..
            }
        ));
        let tail = Ipv4Addr::new(100, 64, 0, 1);
        let literal = joined(&tail.to_string()).unwrap();
        assert!(matches!(
            literal.target,
            wire::Target::Tailscale {
                expected_instance: None,
                ..
            }
        ));
        // A failed join names a host by the name it was typed as; an address typed is no
        // name, so its failure names the address alone.
        assert_eq!((lan.name, literal.name), (None, None));
    }

    #[test]
    fn default_port_is_accepted_and_other_ports_explain_themselves() {
        let ip = Ipv4Addr::new(10, 0, 0, 20);
        let route = SocketAddr::new(ip.into(), rdx_control::PUBLIC_PORT).to_string();
        assert!(matches!(
            joined(&route).unwrap().target,
            wire::Target::Lan { route: actual, .. } if actual == route
        ));
        assert_eq!(without_default_port("192.0.2.20:49379"), "192.0.2.20");
        assert_eq!(without_default_port("[2001:db8::1]:49379"), "[2001:db8::1]");
        assert_eq!(without_default_port("studio:49379"), "studio");
        for unchanged in [
            "192.0.2.20:1234",
            "192.0.2.20",
            "studio",
            "2001:db8::1",
            "2001:db8::49379",
            "[2001:db8::1]:80",
            ":49379",
        ] {
            assert_eq!(without_default_port(unchanged), unchanged);
        }
        let error = joined(&format!("{ip}:1234")).unwrap_err().to_string();
        assert!(error.contains("port RDX does not use"), "{error}");
        assert!(error.contains("rdx join 192.0.2.20"), "{error}");
        let tail = Ipv4Addr::new(100, 64, 0, 1);
        assert!(matches!(
            joined(&format!("{tail}:{}", rdx_control::PUBLIC_PORT))
                .unwrap()
                .target,
            wire::Target::Tailscale { .. }
        ));
    }

    #[test]
    fn names_without_tailscale_point_lan_users_at_the_host_address() {
        use rdx_session::ResolveError;
        for error in [ResolveError::NotRunning, ResolveError::NotFound] {
            let message = join_error("studio", &error);
            assert!(message.contains("rdx host shows"), "{message}");
            assert!(message.contains("as rdx devices lists it"), "{message}");
        }
        assert!(join_error("studio", &ResolveError::NotRunning)
            .starts_with("'studio' isn't a Tailscale device here"));
        assert_eq!(
            join_error("studio", &ResolveError::Ambiguous),
            ResolveError::Ambiguous.to_string()
        );
    }

    /// `rdx join` asks the owner for nothing it did not ask before. An installed viewer from
    /// before a field ends the connection of an open that carries it, and with it the join.
    /// `--display <n>` adds only its own field, and so does the app `rdx stream` opens.
    #[cfg(target_os = "macos")]
    #[test]
    fn rdx_join_sends_the_open_it_always_sent() {
        let target = r#"{"kind":"lan","route":"ROUTE","saved":null,"expected_instance":null}"#;
        let plain = format!(r#","mode":"direct","target":{target}}}"#);
        assert_eq!(sent_open(Showing::default()), plain);
        let asked = format!(r#","mode":"direct","target":{target},"display":3}}"#);
        let display = Showing {
            display: Some(3),
            ..Showing::default()
        };
        assert_eq!(sent_open(display), asked);
        let app = format!(r#","mode":"direct","target":{target},"app":"com.apple.TextEdit"}}"#);
        let window = Showing {
            app: Some("com.apple.TextEdit"),
            ..Showing::default()
        };
        assert_eq!(sent_open(window), app);
    }

    /// What follows the request id in the open `rdx join` sends, the route written ROUTE.
    #[cfg(target_os = "macos")]
    fn sent_open(showing: Showing<'_>) -> String {
        struct NoopFront;
        impl JoinFront for NoopFront {
            fn check(&mut self) -> io::Result<()> {
                Ok(())
            }
            fn begin_code(&mut self) -> io::Result<()> {
                Ok(())
            }
            fn poll_code(&mut self) -> io::Result<Option<wire::PairingCode>> {
                Ok(None)
            }
            fn end_code(&mut self) {}
            fn launching(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let owner = OwnerInstance::from_bytes([1; 32]);
        let (client, mut server) = UnixStream::pair().unwrap();
        let path = std::path::PathBuf::from("/unused-synthetic-owner");
        let mut connection = Connection::for_test(client, owner, path);
        let mut terminal = NoopFront;
        let route = SocketAddr::new(Ipv4Addr::new(10, 0, 0, 7).into(), 49379).to_string();
        let target = wire::Target::Lan {
            route: route.clone(),
            saved: None,
            expected_instance: None,
        };
        // The owner reads the open and goes away, which ends the join.
        let owner_side = thread::spawn(move || crate::owner_client::sent_json(&mut server));
        let (mut output, mut key) = (Vec::new(), None);
        let joined = direct_showing_for_test(
            &mut connection,
            target,
            showing,
            &mut terminal,
            &mut output,
            &mut key,
        );
        assert!(joined.is_err());
        let open = owner_side.join().unwrap();
        let (request, rest) = open
            .strip_prefix(r#"{"kind":"open","request":""#)
            .and_then(|open| open.split_once('"'))
            .expect("not an open");
        assert_eq!(request.len(), 64);
        rest.replace(&route, "ROUTE")
    }

    /// The owner bound the join, said that the host offers no Direct session, and ended the
    /// attempt, as the app's owner does: `rdx join` ends with what gives a host Direct
    /// sessions, the host named at the address it was reached at, and how to join it meanwhile.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_owner_answer_without_direct_sessions_ends_the_join_with_what_the_host_needs() {
        struct NoopFront;
        impl JoinFront for NoopFront {
            fn check(&mut self) -> io::Result<()> {
                Ok(())
            }
            fn begin_code(&mut self) -> io::Result<()> {
                Ok(())
            }
            fn poll_code(&mut self) -> io::Result<Option<wire::PairingCode>> {
                Ok(None)
            }
            fn end_code(&mut self) {}
            fn launching(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut control = rdx_control::client_owner::Owner::new().unwrap();
        let owner = control.incarnation();
        let (client, mut server) = UnixStream::pair().unwrap();
        let path = std::path::PathBuf::from("/unused-synthetic-owner");
        let mut connection = Connection::for_test(client, owner, path);
        let mut terminal = NoopFront;
        let route = SocketAddr::new(Ipv4Addr::new(10, 0, 0, 20).into(), 49379);
        let machine = route.ip().to_string();
        let target = wire::Target::Lan {
            route: route.to_string(),
            saved: None,
            expected_instance: None,
        };
        let owner_side = thread::spawn(move || {
            let Command::Open { request, .. } = wire::read_terminal_command(&mut server).unwrap()
            else {
                panic!("the join sent no open");
            };
            let now = Instant::now();
            let terminal = control.accept_terminal(now).unwrap();
            let attempt = control.open(terminal, request, RequestMode::Direct, now);
            let attempt = attempt.unwrap();
            let code = wire::ErrorCode::DirectUnavailable;
            let outcome = ViewerOutcome::Fatal;
            let said = [
                Event::Bound { owner, attempt },
                Event::Error { code },
                Event::Ended { attempt, outcome },
            ];
            for event in &said {
                wire::write_terminal_event(&mut server, event).unwrap();
            }
            server
        });
        let (mut output, mut key) = (Vec::new(), None);
        let joined = direct_for_test(
            &mut connection,
            target,
            &mut terminal,
            &mut output,
            &mut key,
        );
        // The owner side ends once the join is done with its connection, whatever it read.
        drop(connection);
        let expected = format!(
            "This host does not offer Direct sessions. A host offers them when RDX on it is up \
             to date (rdx update {machine}) and it has an H.264 encoder; a Linux host built from \
             source also needs the linux-direct-session feature."
        );
        assert_eq!(joined.unwrap_err().to_string(), expected);
        assert!(key.is_none());
        drop(owner_side.join().unwrap());
    }

    #[test]
    fn stale_same_route_does_not_preselect_saved_handle() {
        let route = "192.0.2.7:49379";
        let mut inventory = OwnerInventory {
            owner: OwnerInstance::from_bytes([7; 32]),
            devices: vec![wire::SavedDevice {
                handle: [8; 16],
                route: route.into(),
                state: wire::SavedDeviceState::Unreachable {},
            }],
            partial: false,
        };
        assert_eq!(saved_handle_at_route(&inventory, route), None);
        inventory.devices[0].state = wire::SavedDeviceState::Authenticated {
            instance: "07".repeat(32).parse().unwrap(),
            snapshot: Box::new(rdx_control::HostSnapshot::default()),
        };
        assert_eq!(saved_handle_at_route(&inventory, route), Some([8; 16]));
        inventory.devices.push(inventory.devices[0].clone());
        assert_eq!(saved_handle_at_route(&inventory, route), None);
        inventory.devices.pop();
        inventory.partial = true;
        assert_eq!(saved_handle_at_route(&inventory, route), None);
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod discovery_tests {
    use super::*;
    use rdx_control::client_owner::Owner;
    use std::{os::unix::net::UnixStream, path::PathBuf};
    fn source() -> (InstalledDiscovery, UnixStream, Owner) {
        let owner = Owner::new().unwrap();
        let (client, server) = UnixStream::pair().unwrap();
        let connection = Connection::for_test(
            client,
            owner.incarnation(),
            PathBuf::from("/unused-synthetic-owner"),
        );
        let watch = WatchId::new().unwrap();
        let source = InstalledDiscovery::watching(connection, watch, Asked::default());
        (source, server, owner)
    }
    /// The owner's end goes away, as it does when the owner exits. Dropping it would close only
    /// this process's descriptor: a child another test spawns meanwhile can hold a copy, and the
    /// channel then stays open until that child exits. A shutdown ends every copy.
    fn hang_up(server: UnixStream) {
        server.shutdown(std::net::Shutdown::Both).unwrap();
    }
    #[test]
    fn expired_selection_before_bound_resumes_discovery_without_cleanup_claim() {
        let (mut source, mut server, _) = source();
        let mut viewer = source
            .open(
                ManagedTarget::Observed(SelectionId::new().unwrap()),
                &mut || Ok(()),
            )
            .unwrap();
        assert!(matches!(
            wire::read_terminal_command(&mut server).unwrap(),
            Command::OpenObserved { .. }
        ));
        wire::write_terminal_event(
            &mut server,
            &Event::Error {
                code: wire::ErrorCode::Expired,
            },
        )
        .unwrap();
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(ViewerEvent::Rejected)
        ));
        assert!(viewer.key.is_none());
        source.resume(viewer).unwrap();
        source.poll().unwrap();
        assert!(
            matches!(wire::read_terminal_command(&mut server).unwrap(),Command::DiscoverPoll {watch} if watch==source.watch)
        );
    }
    /// The answer is the owner's latest word: a snapshot without one says the owner has none
    /// now, and the interface must not go on showing an older one.
    #[cfg(target_os = "macos")]
    #[test]
    fn what_the_viewers_local_network_check_found_is_what_the_owners_last_snapshot_said() {
        let (mut source, mut server, _) = source();
        let watch = source.watch;
        let snapshot = |local_network| Event::DiscoverySnapshot {
            watch,
            rows: Vec::new(),
            partial: false,
            cause: None,
            local_network,
        };
        assert_eq!(source.local_network(), None);
        let denied = Some(wire::LocalNetworkAnswer::Denied);
        wire::write_terminal_event(&mut server, &snapshot(denied)).unwrap();
        source.poll().unwrap();
        assert_eq!(source.local_network(), denied);
        wire::write_terminal_event(&mut server, &snapshot(None)).unwrap();
        source.poll().unwrap();
        assert_eq!(source.local_network(), None);
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn a_resumed_discovery_has_no_current_list_until_the_owner_answers_again() {
        let (mut source, mut server, _) = source();
        let selection = SelectionId::new().unwrap();
        let mut viewer = source
            .open(ManagedTarget::Observed(selection), &mut || Ok(()))
            .unwrap();
        let expired = Event::Error {
            code: wire::ErrorCode::Expired,
        };
        wire::write_terminal_event(&mut server, &expired).unwrap();
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(ViewerEvent::Rejected)
        ));
        source.resume(viewer).unwrap();
        assert!(source.poll().unwrap().0.is_empty());
        assert!(!source.has_current_snapshot());
        let row = wire::DiscoveryRow {
            selection,
            name: "Synthetic host".into(),
            trust: wire::DiscoveryTrust::Unverified,
            saved: None,
        };
        let snapshot = Event::DiscoverySnapshot {
            watch: source.watch,
            rows: vec![row],
            partial: false,
            cause: None,
            local_network: None,
        };
        wire::write_terminal_event(&mut server, &snapshot).unwrap();
        let (rows, _) = source.poll().unwrap();
        assert!(source.has_current_snapshot());
        assert!(matches!(rows.as_slice(), [row] if row.selection == selection));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_dead_owner_channel_before_the_owner_bound_an_attempt_started_no_session() {
        let (mut source, server, _) = source();
        let mut viewer = source
            .open(
                ManagedTarget::Observed(SelectionId::new().unwrap()),
                &mut || Ok(()),
            )
            .unwrap();
        hang_up(server);
        assert!(viewer.poll().is_err());
        assert!(!viewer.has_attempt());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_dead_owner_channel_after_the_owner_bound_an_attempt_leaves_cleanup_unknown() {
        let (mut source, mut server, mut owner) = source();
        let mut viewer = source
            .open(
                ManagedTarget::Observed(SelectionId::new().unwrap()),
                &mut || Ok(()),
            )
            .unwrap();
        let Command::OpenObserved { request, .. } =
            wire::read_terminal_command(&mut server).unwrap()
        else {
            panic!()
        };
        let connection = owner.accept_terminal(Instant::now()).unwrap();
        let attempt = owner
            .open(connection, request, RequestMode::Managed, Instant::now())
            .unwrap();
        let bound = Event::Bound {
            owner: owner.incarnation(),
            attempt,
        };
        wire::write_terminal_event(&mut server, &bound).unwrap();
        assert!(matches!(viewer.poll().unwrap(), Some(ViewerEvent::Bound)));
        hang_up(server);
        assert!(viewer.poll().is_err());
        assert!(viewer.has_attempt());
    }

    /// A managed viewer whose owner bound an attempt to its open; nothing is reported yet.
    #[cfg(target_os = "macos")]
    fn bound_viewer() -> (ManagedViewer, UnixStream, AttemptKey) {
        let (mut source, mut server, mut owner) = source();
        let target = ManagedTarget::Observed(SelectionId::new().unwrap());
        let viewer = source.open(target, &mut || Ok(())).unwrap();
        let Command::OpenObserved { request, .. } =
            wire::read_terminal_command(&mut server).unwrap()
        else {
            panic!()
        };
        let now = Instant::now();
        let connection = owner.accept_terminal(now).unwrap();
        let mode = RequestMode::Managed;
        let attempt = owner.open(connection, request, mode, now).unwrap();
        let bound = Event::Bound {
            owner: owner.incarnation(),
            attempt,
        };
        wire::write_terminal_event(&mut server, &bound).unwrap();
        (viewer, server, attempt)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_bound_attempt_reports_its_acceptance_every_phase_and_why_it_is_ending() {
        use AttemptPhase::{Active, Connecting, Negotiating, Starting};
        let (mut viewer, mut server, attempt) = bound_viewer();
        // Each phase once, and the desktop's two again as the owner repeats them.
        for phase in [
            Starting,
            Connecting,
            Negotiating,
            Negotiating,
            Active,
            Active,
        ] {
            let progress = Event::Progress { attempt, phase };
            wire::write_terminal_event(&mut server, &progress).unwrap();
        }
        let code = wire::ErrorCode::ConnectionFailed;
        wire::write_terminal_event(&mut server, &Event::Error { code }).unwrap();
        let outcome = ViewerOutcome::ConnectionLost;
        let ended = Event::Ended { attempt, outcome };
        wire::write_terminal_event(&mut server, &ended).unwrap();
        // What this side sent before it read the end is refused after it.
        let code = wire::ErrorCode::InvalidRequest;
        wire::write_terminal_event(&mut server, &Event::Error { code }).unwrap();
        let mut next = || viewer.poll().unwrap();
        assert!(matches!(next(), Some(ViewerEvent::Bound)));
        assert!(matches!(next(), Some(ViewerEvent::Phase(Starting))));
        assert!(matches!(next(), Some(ViewerEvent::Phase(Connecting))));
        // The first report of the desktop opening and of it showing keep their own events.
        assert!(matches!(next(), Some(ViewerEvent::Opened)));
        assert!(matches!(next(), Some(ViewerEvent::Phase(Negotiating))));
        assert!(matches!(next(), Some(ViewerEvent::Connected)));
        assert!(matches!(next(), Some(ViewerEvent::Phase(Active))));
        assert!(matches!(
            next(),
            Some(ViewerEvent::Failure(wire::ErrorCode::ConnectionFailed))
        ));
        assert!(matches!(
            next(),
            Some(ViewerEvent::Ended(ViewerOutcome::ConnectionLost))
        ));
        // The refusal explains nothing: the attempt it answers has ended.
        assert!(next().is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_error_for_an_attempt_the_owner_is_stopping_is_not_its_reason() {
        let (mut source, mut server, mut owner) = source();
        let target = ManagedTarget::Observed(SelectionId::new().unwrap());
        let mut viewer = source.open(target, &mut || Ok(())).unwrap();
        let Command::OpenObserved { request, .. } =
            wire::read_terminal_command(&mut server).unwrap()
        else {
            panic!()
        };
        let now = Instant::now();
        let connection = owner.accept_terminal(now).unwrap();
        let mode = RequestMode::Managed;
        let attempt = owner.open(connection, request, mode, now).unwrap();
        let incarnation = owner.incarnation();
        let bound = |attempt| Event::Bound {
            owner: incarnation,
            attempt,
        };
        // The owner stops the attempt at a limit of its own, and refuses a pairing code that
        // was sent before its report of that was read here.
        let phase = AttemptPhase::Stopping;
        let code = wire::ErrorCode::InvalidRequest;
        let outcome = ViewerOutcome::ConnectionLost;
        for event in [
            bound(attempt),
            Event::Progress { attempt, phase },
            Event::Error { code },
            Event::Ended { attempt, outcome },
        ] {
            wire::write_terminal_event(&mut server, &event).unwrap();
        }
        assert!(matches!(viewer.poll().unwrap(), Some(ViewerEvent::Bound)));
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(ViewerEvent::Phase(AttemptPhase::Stopping))
        ));
        assert!(viewer.poll().unwrap().is_none());
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(ViewerEvent::Ended(ViewerOutcome::ConnectionLost))
        ));

        // The attempt that replaces it has its own errors for its reasons again.
        owner.cancel(connection, attempt, now).unwrap();
        owner.cleanup_complete(attempt).unwrap();
        viewer.retry().unwrap();
        let next = owner.managed_retry(connection, attempt, now).unwrap();
        wire::write_terminal_event(&mut server, &bound(next)).unwrap();
        let code = wire::ErrorCode::ConnectionFailed;
        wire::write_terminal_event(&mut server, &Event::Error { code }).unwrap();
        assert!(matches!(viewer.poll().unwrap(), Some(ViewerEvent::Bound)));
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(ViewerEvent::Failure(wire::ErrorCode::ConnectionFailed))
        ));
    }

    /// A connection to an owner that answers the first command with `answer`, or closes on it.
    #[cfg(target_os = "macos")]
    fn begun(
        mode: Option<wire::DiscoveryMode>,
        answer: Option<Event>,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<Begun> {
        let owner = Owner::new().unwrap();
        let (client, mut server) = UnixStream::pair().unwrap();
        let path = PathBuf::from("/unused-synthetic-owner");
        let connection = Connection::for_test(client, owner.incarnation(), path);
        let peer = std::thread::spawn(move || {
            let command = wire::read_terminal_command(&mut server);
            if let Some(answer) = answer {
                wire::write_terminal_event(&mut server, &answer).unwrap();
            }
            matches!(command, Ok(Command::DiscoverStart { mode: sent, .. }) if sent == mode)
        });
        let asked = Asked {
            mode,
            ..Asked::default()
        };
        let begun = InstalledDiscovery::begin(connection, asked, check);
        assert!(peer.join().unwrap(), "the start named another mode");
        begun
    }

    #[cfg(target_os = "macos")]
    fn first_snapshot() -> Event {
        Event::DiscoverySnapshot {
            watch: WatchId::new().unwrap(),
            rows: Vec::new(),
            partial: false,
            cause: None,
            local_network: None,
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_owner_that_closes_on_a_browse_start_refused_it_and_any_answer_is_not_a_refusal() {
        let browse = Some(wire::DiscoveryMode::Browse);
        let refused = begun(browse, None, &mut || Ok(()));
        assert!(matches!(refused, Ok(Err(_))));
        let Ok(Ok(source)) = begun(browse, Some(first_snapshot()), &mut || Ok(())) else {
            panic!("a browse watch did not start");
        };
        assert!(source.is_browse());
        let busy = Event::Error {
            code: wire::ErrorCode::Busy,
        };
        let Err(error) = begun(browse, Some(busy), &mut || Ok(())) else {
            panic!("an owner error started a watch");
        };
        assert!(error.to_string().contains("already in use"), "{error}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_cancelled_browse_start_and_a_closed_plain_start_are_failures() {
        // The first check lets the command out; the cancel arrives while waiting for the answer.
        let mut checks = 0;
        let mut cancel_after_send = || {
            checks += 1;
            if checks > 1 {
                Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
            } else {
                Ok(())
            }
        };
        let browse = Some(wire::DiscoveryMode::Browse);
        let cancelled = begun(browse, None, &mut cancel_after_send);
        assert!(matches!(cancelled, Err(error) if error.kind() == io::ErrorKind::Interrupted));
        let Ok(Ok(plain)) = begun(None, Some(first_snapshot()), &mut || Ok(())) else {
            panic!("a plain watch did not start");
        };
        assert!(!plain.is_browse());
        assert!(begun(None, None, &mut || Ok(())).is_err());
    }

    /// A browse start against an owner that ends the connection of each of the first
    /// `refusals` starts it is sent, as an installed viewer does with one it cannot decode,
    /// and answers the next: every start as it was sent, and the watch that began.
    /// `declined` is what the caller knows from before that the viewer turned down, and comes
    /// back as what it knows after.
    #[cfg(target_os = "macos")]
    fn browse_against(
        refusals: usize,
        mut declined: Declined,
    ) -> (Vec<String>, InstalledDiscovery, Declined) {
        let socket = crate::owner_client::OwnerSocket::bind();
        let owner = Owner::new().unwrap().incarnation();
        let path = socket.path.clone();
        let peer = std::thread::spawn(move || {
            let mut starts = Vec::new();
            for start in 0..=refusals {
                let (mut stream, json) = socket.hear(owner);
                starts.push(json);
                if start == refusals {
                    wire::write_terminal_event(&mut stream, &first_snapshot()).unwrap();
                }
            }
            starts
        });
        let connection = Connection::connect_for_test(&path, owner, &mut || Ok(())).unwrap();
        let source = InstalledDiscovery::browse_on(connection, &mut declined, &mut || Ok(()));
        (peer.join().unwrap(), source.unwrap(), declined)
    }

    /// The installed viewer may be older than this CLI. It ends the connection of a start it
    /// cannot decode, and what it is asked next must be what a CLI of its own time sent.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_browse_start_falls_back_on_the_same_owner_to_the_bytes_an_older_viewer_knows() {
        let checked =
            r#"{"kind":"discover_start","mode":"browse","detail":"steps","list":"checked"}"#;
        let explained =
            r#"{"kind":"discover_start","mode":"browse","detail":"steps","list":"explained"}"#;
        let with_steps = r#"{"kind":"discover_start","mode":"browse","detail":"steps"}"#;
        let browse = r#"{"kind":"discover_start","mode":"browse"}"#;
        let plain = r#"{"kind":"discover_start"}"#;
        let refused = |is_checked, is_list, is_steps| Declined {
            is_checked,
            is_list,
            is_steps,
        };
        let nothing = Declined::default();
        let (no_check, no_list, no_steps) = (
            refused(true, false, false),
            refused(true, true, false),
            refused(true, true, true),
        );
        let (starts, source, declined) = browse_against(0, nothing);
        assert_eq!(starts, [checked]);
        assert!(source.is_browse() && source.has_steps());
        assert_eq!(declined, nothing);
        // A viewer from before its Local Network check costs one more connection.
        let (starts, source, declined) = browse_against(1, nothing);
        assert_eq!(starts, [checked, explained]);
        assert!(source.is_browse() && source.has_steps());
        assert_eq!(declined, no_check);
        // One from before lists were explained costs two.
        let (starts, source, declined) = browse_against(2, nothing);
        assert_eq!(starts, [checked, explained, with_steps]);
        assert!(source.is_browse() && source.has_steps());
        assert_eq!(declined, no_list);
        // One that browses and knows no steps costs three.
        let (starts, source, declined) = browse_against(3, nothing);
        assert_eq!(starts, [checked, explained, with_steps, browse]);
        assert!(source.is_browse() && !source.has_steps());
        assert_eq!(declined, no_steps);
        // One from before browse mode costs four.
        let (starts, source, _) = browse_against(4, nothing);
        assert_eq!(starts, [checked, explained, with_steps, browse, plain]);
        assert!(!source.is_browse() && !source.has_steps());
        // What a viewer turned down once in a run is not asked of it again.
        let (starts, _, _) = browse_against(0, no_check);
        assert_eq!(starts, [explained]);
        let (starts, source, _) = browse_against(0, no_list);
        assert_eq!(starts, [with_steps]);
        assert!(source.is_browse() && source.has_steps());
        let (starts, source, _) = browse_against(0, no_steps);
        assert_eq!(starts, [browse]);
        assert!(source.is_browse() && !source.has_steps());
        // A list from before the explained one was turned down is not asked to be checked.
        let (starts, _, _) = browse_against(0, refused(false, true, false));
        assert_eq!(starts, [with_steps]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_step_of_the_bound_attempt_is_reported_and_any_other_step_ends_nothing() {
        use std::io::Write;
        use wire::AttemptStep::{CheckingStatus, RequestingDesktop};
        let (mut viewer, mut server, attempt) = bound_viewer();
        let other = AttemptKey {
            request: RequestId::from_bytes([9; 32]),
            ..attempt
        };
        let step = |attempt, step| Event::Step { attempt, step };
        wire::write_terminal_event(&mut server, &step(other, CheckingStatus)).unwrap();
        // A newer owner names a step this build has no words for.
        server.write_all(&later_step_frame(attempt)).unwrap();
        wire::write_terminal_event(&mut server, &step(attempt, CheckingStatus)).unwrap();
        let outcome = ViewerOutcome::ConnectionLost;
        wire::write_terminal_event(&mut server, &Event::Ended { attempt, outcome }).unwrap();
        // Nothing follows an attempt's end, and a step that did would not be of a join.
        wire::write_terminal_event(&mut server, &step(attempt, RequestingDesktop)).unwrap();
        let mut next = || viewer.poll().unwrap();
        assert!(matches!(next(), Some(ViewerEvent::Bound)));
        assert!(next().is_none());
        assert!(next().is_none());
        assert!(matches!(next(), Some(ViewerEvent::Step(CheckingStatus))));
        assert!(matches!(
            next(),
            Some(ViewerEvent::Ended(ViewerOutcome::ConnectionLost))
        ));
        assert!(next().is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_refused_pairing_code_is_remembered_until_the_attempt_is_retried() {
        let (mut source, mut server, mut owner) = source();
        let target = ManagedTarget::Observed(SelectionId::new().unwrap());
        let mut viewer = source.open(target, &mut || Ok(())).unwrap();
        let Command::OpenObserved { request, .. } =
            wire::read_terminal_command(&mut server).unwrap()
        else {
            panic!()
        };
        let connection = owner.accept_terminal(Instant::now()).unwrap();
        let attempt = owner
            .open(connection, request, RequestMode::Managed, Instant::now())
            .unwrap();
        let outcome = ViewerOutcome::ConnectionLost;
        for event in [
            Event::Bound {
                owner: owner.incarnation(),
                attempt,
            },
            Event::Error {
                code: wire::ErrorCode::PairingFailed,
            },
            Event::Ended { attempt, outcome },
        ] {
            wire::write_terminal_event(&mut server, &event).unwrap();
        }
        assert!(matches!(viewer.poll().unwrap(), Some(ViewerEvent::Bound)));
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(ViewerEvent::Failure(wire::ErrorCode::PairingFailed))
        ));
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(ViewerEvent::Ended(ViewerOutcome::ConnectionLost))
        ));
        assert!(viewer.was_pairing_refused());
        viewer.retry().unwrap();
        assert!(!viewer.was_pairing_refused());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn connecting_after_a_code_was_sent_says_that_the_host_accepted_the_code() {
        let (mut source, mut server, mut owner) = source();
        let target = ManagedTarget::Observed(SelectionId::new().unwrap());
        let mut viewer = source.open(target, &mut || Ok(())).unwrap();
        let Command::OpenObserved { request, .. } =
            wire::read_terminal_command(&mut server).unwrap()
        else {
            panic!()
        };
        let connection = owner.accept_terminal(Instant::now()).unwrap();
        let attempt = owner
            .open(connection, request, RequestMode::Managed, Instant::now())
            .unwrap();
        let progress = |phase| Event::Progress { attempt, phase };
        let mut send = |event: Event| wire::write_terminal_event(&mut server, &event).unwrap();
        send(Event::Bound {
            owner: owner.incarnation(),
            attempt,
        });
        // Connecting while no code was sent is a saved pairing at work: nothing was accepted.
        send(progress(AttemptPhase::Connecting));
        send(Event::NeedCode {
            attempt,
            prompt: PromptId::new().unwrap(),
            expires_in_ms: 120_000,
        });
        assert!(matches!(viewer.poll().unwrap(), Some(ViewerEvent::Bound)));
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(ViewerEvent::Phase(AttemptPhase::Connecting))
        ));
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(ViewerEvent::NeedCode { .. })
        ));
        viewer
            .supply_code(wire::PairingCode::parse(b"23456789").unwrap())
            .unwrap();
        // The owner reports the pairing step, and connecting only once the host approved.
        let reported = [AttemptPhase::Pairing, AttemptPhase::Connecting];
        for phase in reported.into_iter().chain([AttemptPhase::Connecting]) {
            send(progress(phase));
        }
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(ViewerEvent::Phase(AttemptPhase::Pairing))
        ));
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(ViewerEvent::CodeAccepted)
        ));
        // It is said once for the code that was sent: after that it is the phase again.
        assert!(matches!(
            viewer.poll().unwrap(),
            Some(ViewerEvent::Phase(AttemptPhase::Connecting))
        ));
    }

    #[test]
    fn discovery_reports_a_closed_owner_connection_so_it_can_start_over() {
        let (mut source, server, _) = source();
        hang_up(server);
        assert!(source.poll().is_err());
    }

    #[test]
    fn managed_code_prompt_renews_watch_and_attempt_and_uses_binary_code_frame() {
        let (mut source, mut server, mut owner) = source();
        let mut viewer = source
            .open(
                ManagedTarget::Observed(SelectionId::new().unwrap()),
                &mut || Ok(()),
            )
            .unwrap();
        let Command::OpenObserved { request, .. } =
            wire::read_terminal_command(&mut server).unwrap()
        else {
            panic!()
        };
        let connection = owner.accept_terminal(Instant::now()).unwrap();
        let attempt = owner
            .open(connection, request, RequestMode::Managed, Instant::now())
            .unwrap();
        wire::write_terminal_event(
            &mut server,
            &Event::Bound {
                owner: owner.incarnation(),
                attempt,
            },
        )
        .unwrap();
        assert!(matches!(viewer.poll().unwrap(), Some(ViewerEvent::Bound)));
        let prompt = PromptId::new().unwrap();
        wire::write_terminal_event(
            &mut server,
            &Event::NeedCode {
                attempt,
                prompt,
                expires_in_ms: 120_000,
            },
        )
        .unwrap();
        viewer.renewed = Instant::now() - Duration::from_secs(2);
        viewer.watch_renewed = viewer.renewed;
        assert!(
            matches!(viewer.poll().unwrap(),Some(ViewerEvent::NeedCode {expires}) if expires>Instant::now()+Duration::from_secs(110))
        );
        assert!(matches!(
            wire::read_terminal_command(&mut server).unwrap(),
            Command::DiscoverPoll { .. }
        ));
        assert!(
            matches!(wire::read_terminal_command(&mut server).unwrap(),Command::Renew {attempt:key,..} if key==attempt)
        );
        viewer
            .supply_code(wire::PairingCode::parse(b"23456789").unwrap())
            .unwrap();
        assert!(
            matches!(wire::read_terminal_command(&mut server).unwrap(),Command::Code {attempt:key,prompt:id,..} if key==attempt && id==prompt)
        );
    }
}
