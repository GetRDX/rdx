//! What `rdx host` prints so another computer can join: commands that work when typed as shown.
use crate::local_facts::{self, Cause};
use rdx_control::{invitation::qr::TailscaleRoute, HostEndpoint, HostTransport};
use rdx_session::SelfDevice;
use std::{
    io::{self, Write},
    net::IpAddr,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const NAME_LOOKUP_LIMIT: Duration = Duration::from_secs(2);
/// The label says how the host is reached, not who may reach it: a host lets in only the
/// devices its access rule allows, and the line under the join lines says which.
const TAILSCALE_LABEL: &str = "  Over Tailscale:          ";
const LAN_LABEL: &str = "  This network:            ";

/// Why a host gives no pairing code over LAN, as a start says it. `allows_lan` reads the
/// saved setting, and is asked only where the host gave no reason.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
pub(crate) fn pairing_notice(
    state: rdx_control::PairingAvailability,
    allows_lan: impl FnOnce() -> bool,
) -> &'static str {
    use rdx_control::PairingAvailability::*;
    match state {
        UnsupportedStorage => "LAN pairing is unavailable because protected storage is unsupported on this filesystem.",
        UnsafeStorage => "LAN pairing is unavailable because the identity directory did not pass its protection checks.",
        CorruptStorage => "LAN pairing is unavailable because the saved identity or approvals are incomplete or corrupt. Existing data was preserved.",
        StorageFailed => "LAN pairing is unavailable because protected storage could not be opened or updated.",
        WorkerFailed => "LAN pairing stopped after an admission worker failed. Restart hosting to retry.",
        _ if !allows_lan() => super::host_lan::OFF_NOTICE,
        _ => "LAN invitation unavailable. This build supports private IPv4 addresses on local broadcast interfaces.",
    }
}

/// What a foreground host says of pairing over LAN. A fault is said once, as it always
/// was. LAN hosting that the saved setting turned off is said each time the host stops
/// listening on this network: it can be turned on and off again while the host runs, and
/// a host that said it once would say nothing the second time. A host without Tailscale
/// listens nowhere then, and says it all the same.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Default)]
pub(crate) struct PairingNotices {
    /// The pairing word the last notice was said for.
    said: Option<rdx_control::PairingAvailability>,
    /// Whether the host listened on this network when it last reported.
    was_on_lan: bool,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl PairingNotices {
    /// `allows_lan` reads the saved setting. It is asked only for a host that gives no
    /// reason for pairing being unavailable, and only when something may be said.
    pub(crate) fn observe(
        &mut self,
        snapshot: &rdx_control::HostSnapshot,
        allows_lan: impl FnOnce() -> bool,
    ) -> Option<&'static str> {
        use rdx_control::PairingAvailability::{Closed, Open, Unavailable};
        let is_on_lan = has_lan(snapshot);
        let has_closed = std::mem::replace(&mut self.was_on_lan, is_on_lan) && !is_on_lan;
        let pairing = snapshot.pairing;
        if matches!(pairing, Closed | Open) {
            return None;
        }
        // A host that does not listen yet says "unavailable" only because it is starting.
        let is_shown = pairing != Unavailable || snapshot.listener == "listening";
        let notice = if is_shown && self.said != Some(pairing) {
            pairing_notice(pairing, allows_lan)
        } else if has_closed && pairing == Unavailable && !allows_lan() {
            super::host_lan::OFF_NOTICE
        } else {
            return None;
        };
        self.said = Some(pairing);
        Some(notice)
    }
}

/// Whether the pairing code a terminal's host had open closed while the host still listens
/// on this network: it ran out, paired a device, or took no more starts. Only the last is said
/// (`host_invitation::say_used_up`), once the host is asked which it was.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Default)]
pub(crate) struct OpenCode {
    was_open: bool,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl OpenCode {
    /// True for the report in which an open code closed. LAN hosting that stopped closes
    /// the code too, which `PairingNotices` says.
    pub(crate) fn closed(&mut self, snapshot: &rdx_control::HostSnapshot) -> bool {
        use rdx_control::PairingAvailability::{Closed, Open};
        let was_open = std::mem::replace(&mut self.was_open, snapshot.pairing == Open);
        was_open && snapshot.pairing == Closed && has_lan(snapshot)
    }
}

/// Whether a host reports an endpoint on this network.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn has_lan(snapshot: &rdx_control::HostSnapshot) -> bool {
    snapshot
        .endpoints
        .iter()
        .any(|endpoint| endpoint.transport == rdx_control::HostTransport::Lan)
}

/// Whether a host start may ask the host for a pairing code. A caller that cannot show the
/// code where the start prints (the full-screen interface) withholds: a code requested anyway
/// would be consumed unseen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invitations {
    Request,
    Withhold,
}

/// How long a start waits for the causes the local Tailscale shows, where it asks for them.
/// A start that cannot wait longer, as a Windows one that also keeps the host alive, says
/// nothing then and asks again with its next line.
const CAUSE_WAIT: Duration = Duration::from_millis(300);

/// The causes the local Tailscale shows for RDX over Tailscale not working on this computer
/// (`local_facts`), read once in the background beside the name.
enum Causes {
    /// Not read yet, and whether the short wait for it was spent.
    Pending(mpsc::Receiver<Vec<Cause>>, bool),
    Read(Vec<Cause>),
}

/// This computer's Tailscale short name, looked up once in the background.
pub struct SelfName {
    pending: Option<thread::JoinHandle<Option<SelfDevice>>>,
    device: Option<SelfDevice>,
    causes: Causes,
}

/// This computer's own Tailscale node, as the local Tailscale names it, waiting at most two
/// seconds for it. None where that gives no answer in time.
pub fn this_device() -> Option<SelfDevice> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime
        .block_on(async { tokio::time::timeout(NAME_LOOKUP_LIMIT, SelfDevice::discover()).await })
        .ok()?
        .ok()
}

impl SelfName {
    pub fn lookup() -> Self {
        let pending = thread::spawn(this_device);
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(local_facts::read_causes());
        });
        Self {
            pending: Some(pending),
            device: None,
            causes: Causes::Pending(receiver, false),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fixed(device: Option<SelfDevice>) -> Self {
        Self {
            pending: None,
            device,
            causes: Causes::Read(Vec::new()),
        }
    }

    /// Like `fixed`, with the causes the local Tailscale showed.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixed_with_causes(device: Option<SelfDevice>, causes: Vec<Cause>) -> Self {
        Self {
            causes: Causes::Read(causes),
            ..Self::fixed(device)
        }
    }

    /// The causes the local Tailscale showed, once they are read. None while the read is
    /// still under way after the short wait; nothing is then guessed.
    pub fn causes(&mut self) -> Option<&[Cause]> {
        if let Causes::Pending(receiver, has_waited) = &mut self.causes {
            // The first call waits a moment, so that a start whose read is quick says the
            // causes with its first lines; later calls only look, and never hold a start up.
            let received = if std::mem::replace(has_waited, true) {
                receiver.try_recv().map_err(|error| match error {
                    mpsc::TryRecvError::Empty => mpsc::RecvTimeoutError::Timeout,
                    mpsc::TryRecvError::Disconnected => mpsc::RecvTimeoutError::Disconnected,
                })
            } else {
                receiver.recv_timeout(CAUSE_WAIT)
            };
            match received {
                Ok(read) => self.causes = Causes::Read(read),
                Err(mpsc::RecvTimeoutError::Timeout) => return None,
                Err(mpsc::RecvTimeoutError::Disconnected) => self.causes = Causes::Read(Vec::new()),
            }
        }
        match &self.causes {
            Causes::Read(read) => Some(read),
            Causes::Pending(..) => None,
        }
    }

    /// The name to type for a Tailscale endpoint of this computer; the address when
    /// the name is unknown or belongs to other addresses.
    pub fn target(&mut self, ip: IpAddr) -> String {
        self.device()
            .and_then(|device| device.name_for(ip))
            .map_or_else(|| ip.to_string(), str::to_owned)
    }

    /// This computer's Tailscale node, once the lookup has answered or given up.
    pub fn device(&mut self) -> Option<&SelfDevice> {
        if let Some(pending) = self.pending.take() {
            self.device = pending.join().ok().flatten();
        }
        self.device.as_ref()
    }
}

pub fn join_line(transport: HostTransport, target: &str) -> String {
    let label = match transport {
        HostTransport::Tailscale => TAILSCALE_LABEL,
        HostTransport::Lan => LAN_LABEL,
    };
    format!("{label}{}", join_command(target))
}

/// Whether `line` is the join line of an address on this network, as `join_line` writes it.
// Only the Windows interface reads back what a host start wrote.
#[cfg_attr(
    not(all(target_os = "windows", feature = "windows-host-catalog")),
    allow(dead_code)
)]
pub fn is_lan_join_line(line: &str) -> bool {
    line.starts_with(LAN_LABEL)
}

/// The command alone, for a screen that has its own label for it.
pub fn join_command(target: &str) -> String {
    format!("rdx join {target}")
}

/// Tracks which join commands were already printed, so each appears once.
#[derive(Default)]
pub struct JoinLines {
    shown: Vec<String>,
    access: AccessLine,
    /// Whether the causes the local Tailscale showed were said, or found to be none.
    are_causes_said: bool,
    /// The Tailscale route of the latest snapshot `observe_route` was given, and the instance
    /// of the host that reported it.
    route: Option<(String, TailscaleRoute)>,
    /// The code-free QR code drawn last (`host_qr::write_host_code`).
    pub(crate) host_code: Option<super::host_qr::HostCode>,
}

/// The line that says who may use the Tailscale join line. It is owed once a Tailscale join
/// line was printed, and written once.
#[derive(Default, PartialEq, Eq)]
enum AccessLine {
    #[default]
    NotOwed,
    /// Since the first Tailscale join line was printed, at this time.
    Owed(Instant),
    Written,
}

impl JoinLines {
    pub fn update(&mut self, endpoints: &[HostEndpoint], names: &mut SelfName) -> Vec<String> {
        let mut ordered: Vec<_> = endpoints.iter().collect();
        // Tailscale first: it needs no code, so it is the easier way in.
        ordered.sort_by_key(|endpoint| endpoint.transport != HostTransport::Tailscale);
        let mut fresh = Vec::new();
        for endpoint in ordered {
            let ip = endpoint.address.ip();
            let target = match endpoint.transport {
                HostTransport::Tailscale => names.target(ip),
                HostTransport::Lan => ip.to_string(),
            };
            let line = join_line(endpoint.transport, &target);
            if self.mark(&line) {
                fresh.push(line);
                self.owe_access_line(endpoint.transport);
            }
        }
        fresh
    }

    /// Under the join lines of a snapshot, once: why RDX over Tailscale cannot work on this
    /// computer, where the local Tailscale shows a reason. The caller asks after it has
    /// presented the snapshot's join lines, also when there are none (LAN hosting off and
    /// Tailscale stopped), and not from `update`, which the interface calls twice for one
    /// snapshot. A host start reads the causes beside its own name; one that is not yet read
    /// is asked for again after the next snapshot.
    pub fn causes(&mut self, names: &mut SelfName) -> Vec<String> {
        if self.are_causes_said {
            return Vec::new();
        }
        let Some(causes) = names.causes() else {
            return Vec::new();
        };
        self.are_causes_said = true;
        causes.iter().map(|cause| cause.line().to_owned()).collect()
    }

    fn owe_access_line(&mut self, shown: HostTransport) {
        if shown == HostTransport::Tailscale && self.access == AccessLine::NotOwed {
            self.access = AccessLine::Owed(Instant::now());
        }
    }

    /// Forgets the lines for this network, so that they are printed again when the host
    /// is back on it: LAN hosting can be turned off and on again while a host runs.
    pub fn forget_lan(&mut self) {
        self.shown.retain(|line| !line.starts_with(LAN_LABEL));
    }

    /// Takes the Tailscale route a QR code names from a snapshot of the host that answered
    /// with `instance`, in place of any earlier one: a host that no longer reports one has none.
    /// Looks this computer's name up, which can wait, only for a snapshot with such a route.
    pub fn observe_route(
        &mut self,
        instance: &str,
        endpoints: &[HostEndpoint],
        names: &mut SelfName,
    ) {
        let route = super::host_qr::route(endpoints, || names.device());
        self.route = route.map(|route| (instance.to_owned(), route));
    }

    /// The route the host that answered with `instance` reported last; None for another host.
    pub fn route_for(&self, instance: &str) -> Option<TailscaleRoute> {
        self.route
            .as_ref()
            .filter(|(observed, _)| observed == instance)
            .map(|(_, route)| *route)
    }

    /// Records `line` as shown; `false` when it was already printed.
    pub fn mark(&mut self, line: &str) -> bool {
        if self.shown.iter().any(|shown| shown == line) {
            return false;
        }
        self.shown.push(line.to_owned());
        true
    }
}

/// Writes, once and under the first Tailscale join line, who the host that answered with
/// `instance` lets in over Tailscale. A host that is not confirmed to keep to the access
/// rule is not said to (`host_access::rule`). The full-screen interface says it in a line of
/// its own and does not call this. It waits up to two seconds for a host that has not saved
/// its report yet, so it is not for a thread that also keeps the host alive.
pub fn write_access_line(
    output: &mut impl Write,
    lines: &mut JoinLines,
    instance: &str,
) -> io::Result<()> {
    let say = |_: Duration| Some(super::host_access::banner(instance));
    write_access_line_once(output, lines, say).map(|_| ())
}

/// Writes the same line without waiting. `say` is asked for it, with how long the line has
/// been owed, only while it is owed; when `say` cannot say it yet, the line stays owed and
/// the next call asks again. Returns whether it is still owed, so that a start can hold
/// back what belongs under it.
pub fn write_access_line_once(
    output: &mut impl Write,
    lines: &mut JoinLines,
    say: impl FnOnce(Duration) -> Option<&'static str>,
) -> io::Result<bool> {
    let AccessLine::Owed(since) = lines.access else {
        return Ok(false);
    };
    let Some(line) = say(since.elapsed()) else {
        return Ok(true);
    };
    lines.access = AccessLine::Written;
    writeln!(output, "{line}")?;
    Ok(false)
}

/// How each pairing-code line begins. `is_code_line` keys on these, so a screen that must not
/// show the code can drop exactly the lines this module writes.
const CODE_LABEL: &str = "  Pairing code:";
const NEW_CODE_LABEL: &str = "  New pairing code:";
const CODE_COLUMN: usize = 27;

/// True when `line` (without its newline) is one that `write_code` wrote.
pub fn is_code_line(line: &[u8]) -> bool {
    [CODE_LABEL, NEW_CODE_LABEL]
        .iter()
        .any(|label| line.starts_with(label.as_bytes()))
}

/// Writes the pairing code as `ABCD-2345` without building a string that holds it.
pub fn write_code(output: &mut impl Write, code: &[u8; 8], replaces: bool) -> io::Result<()> {
    let label = if replaces { NEW_CODE_LABEL } else { CODE_LABEL };
    write!(output, "{label:<CODE_COLUMN$}")?;
    output.write_all(&code[..4])?;
    output.write_all(b"-")?;
    output.write_all(&code[4..])?;
    writeln!(
        output,
        "   ({}; expires in 2 min)",
        if replaces {
            "replaces the earlier code"
        } else {
            "first LAN join only"
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(transport: HostTransport, address: &str) -> HostEndpoint {
        HostEndpoint {
            transport,
            address: address.parse().unwrap(),
        }
    }

    /// A host that listens, with pairing at `pairing`, and an address on this network or
    /// not.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn lan_snapshot(
        listener: &str,
        has_lan: bool,
        pairing: rdx_control::PairingAvailability,
    ) -> rdx_control::HostSnapshot {
        let lan = endpoint(HostTransport::Lan, "192.0.2.20:49379");
        rdx_control::HostSnapshot {
            listener: listener.into(),
            pairing,
            endpoints: has_lan.then_some(lan).into_iter().collect(),
            ..rdx_control::HostSnapshot::default()
        }
    }

    /// LAN hosting can be switched while a host runs, so a terminal that said once that it
    /// is off would keep saying nothing the next time. It is said each time the host stops
    /// listening on this network by the saved setting, also by a host without Tailscale,
    /// which then listens nowhere. Without a switch everything is said once, as before.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn lan_hosting_turned_off_is_said_each_time_and_a_pairing_fault_once() {
        use rdx_control::PairingAvailability::{Closed, StorageFailed, Unavailable};
        const UNAVAILABLE: &str = "LAN invitation unavailable. This build supports private IPv4 addresses on local broadcast interfaces.";
        let off = crate::host_lan::OFF_NOTICE;
        let unread = || -> bool { panic!("the saved setting is not read here") };
        for listener in ["listening", "starting"] {
            let listens = lan_snapshot("listening", true, Closed);
            let closed = lan_snapshot(listener, false, Unavailable);
            let mut notices = PairingNotices::default();
            assert_eq!(notices.observe(&listens, unread), None);
            for _ in 0..2 {
                assert_eq!(notices.observe(&closed, || false), Some(off), "{listener}");
                assert_eq!(notices.observe(&closed, unread), None, "{listener}");
                assert_eq!(notices.observe(&listens, unread), None);
            }
        }
        // A host that lost its address while the setting is on says why once, and a host
        // that has not listened yet nothing.
        let mut notices = PairingNotices::default();
        let starting = lan_snapshot("starting", false, Unavailable);
        assert_eq!(notices.observe(&starting, unread), None);
        let listens = lan_snapshot("listening", true, Closed);
        let lost = lan_snapshot("listening", false, Unavailable);
        assert_eq!(notices.observe(&listens, unread), None);
        assert_eq!(notices.observe(&lost, || true), Some(UNAVAILABLE));
        assert_eq!(notices.observe(&listens, unread), None);
        assert_eq!(notices.observe(&lost, || true), None);
        // A fault names its reason without the setting, once for as long as it lasts.
        let failed = lan_snapshot("listening", false, StorageFailed);
        let said = notices.observe(&failed, unread).unwrap();
        assert!(said.contains("protected storage could not be opened"));
        assert_eq!(notices.observe(&failed, unread), None);
    }

    /// An open code that closes on a host that still listens here is told once, and a code
    /// that went with LAN hosting is not: that notice is said already.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_closed_code_is_noticed_once_and_only_while_the_host_stays_on_this_network() {
        use rdx_control::PairingAvailability::{Closed, Open, Unavailable};
        let open = lan_snapshot("listening", true, Open);
        let closed = lan_snapshot("listening", true, Closed);
        let off = lan_snapshot("listening", false, Unavailable);
        let mut code = OpenCode::default();
        assert!(!code.closed(&closed), "no code was open");
        assert!(!code.closed(&open));
        assert!(code.closed(&closed));
        assert!(!code.closed(&closed), "once");
        assert!(!code.closed(&open));
        assert!(!code.closed(&off));
        assert!(!code.closed(&closed));
    }

    fn named(ip: &str) -> SelfName {
        SelfName::fixed(Some(SelfDevice {
            name: "studio".into(),
            addresses: vec![ip.parse().unwrap()],
        }))
    }

    #[test]
    fn a_code_line_is_recognised_exactly_as_written() {
        for replaces in [false, true] {
            let mut written = Vec::new();
            write_code(&mut written, b"ABCD2345", replaces).unwrap();
            let line = written.strip_suffix(b"\n").unwrap();
            assert!(is_code_line(line), "replaces={replaces}");
            assert!(String::from_utf8_lossy(line).contains("ABCD-2345"));
        }
        for other in [
            join_line(HostTransport::Lan, "192.0.2.20"),
            "Pairing code: ABCD-2345".to_string(),
            String::new(),
        ] {
            assert!(!is_code_line(other.as_bytes()), "{other:?}");
        }
    }

    #[test]
    fn tailscale_endpoints_print_the_short_name_first_and_lan_the_bare_address() {
        let mut lines = JoinLines::default();
        let shown = lines.update(
            &[
                endpoint(HostTransport::Lan, "192.0.2.20:49379"),
                endpoint(HostTransport::Tailscale, "198.51.100.7:49379"),
                endpoint(HostTransport::Tailscale, "[2001:db8::7]:49379"),
            ],
            &mut named("198.51.100.7"),
        );
        assert_eq!(
            shown,
            [
                "  Over Tailscale:          rdx join studio",
                "  Over Tailscale:          rdx join 2001:db8::7",
                "  This network:            rdx join 192.0.2.20",
            ]
        );
        assert!(!shown.iter().any(|line| line.contains(":49379")));
    }

    #[test]
    fn who_may_join_over_tailscale_is_said_once_and_only_under_a_tailscale_join_line() {
        let mut lines = JoinLines::default();
        let mut names = SelfName::fixed(None);
        let mut output = Vec::new();
        // Whether the line is still owed after `said` was offered for it.
        let mut write = |lines: &mut JoinLines, said: Option<&'static str>| {
            write_access_line_once(&mut output, lines, |_| said).unwrap()
        };
        let lan = endpoint(HostTransport::Lan, "192.0.2.20:49379");
        lines.update(std::slice::from_ref(&lan), &mut names);
        assert!(!write(&mut lines, Some("not owed")));
        let tailscale = endpoint(HostTransport::Tailscale, "198.51.100.7:49379");
        lines.update(&[lan, tailscale], &mut names);
        // A start that cannot say it yet writes nothing and is asked again.
        assert!(write(&mut lines, None));
        assert!(!write(&mut lines, Some("who may join")));
        // A host that moves to another address prints the new join line and not the rule again.
        let moved = endpoint(HostTransport::Tailscale, "198.51.100.8:49379");
        lines.update(&[moved], &mut names);
        assert!(!write(&mut lines, Some("said again")));
        assert_eq!(String::from_utf8(output).unwrap(), "who may join\n");
    }

    /// The causes the local Tailscale shows are asked for after the join lines of a snapshot
    /// (`JoinLines::causes`), once, and `update` itself says none: the interface updates
    /// twice for one snapshot, and a first, empty update must not put them above the join
    /// lines that follow. A host with LAN hosting off and Tailscale stopped has no join line
    /// at all, and its first snapshot still says them.
    #[test]
    fn the_causes_the_local_tailscale_shows_are_said_once_after_the_join_lines_of_a_snapshot() {
        let causes = vec![Cause::Stopped, Cause::KeyExpired];
        let said = [
            "Tailscale is stopped on this computer.",
            "This computer's Tailscale key has expired.",
        ];
        let mut names = SelfName::fixed_with_causes(None, causes.clone());
        let mut lines = JoinLines::default();
        let lan = [endpoint(HostTransport::Lan, "192.0.2.20:49379")];
        // An early empty update says nothing, and the join lines come first.
        assert!(lines.update(&[], &mut names).is_empty());
        assert_eq!(
            lines.update(&lan, &mut names),
            ["  This network:            rdx join 192.0.2.20"]
        );
        assert_eq!(lines.causes(&mut names), said);
        assert!(lines.causes(&mut names).is_empty());
        assert!(lines.update(&lan, &mut names).is_empty());

        // No endpoint at all: the snapshot is presented all the same.
        let mut names = SelfName::fixed_with_causes(None, causes);
        let mut none = JoinLines::default();
        assert!(none.update(&[], &mut names).is_empty());
        assert_eq!(none.causes(&mut names), said);

        // Nothing shown is nothing said.
        let mut quiet = SelfName::fixed_with_causes(None, Vec::new());
        let mut fresh = JoinLines::default();
        assert_eq!(fresh.update(&lan, &mut quiet).len(), 1);
        assert!(fresh.causes(&mut quiet).is_empty());
    }

    #[test]
    fn unknown_names_fall_back_to_the_address_and_lines_print_once() {
        let mut lines = JoinLines::default();
        let mut names = SelfName::fixed(None);
        let endpoints = [endpoint(HostTransport::Tailscale, "198.51.100.7:49379")];
        assert_eq!(
            lines.update(&endpoints, &mut names),
            ["  Over Tailscale:          rdx join 198.51.100.7"]
        );
        assert!(lines.update(&endpoints, &mut names).is_empty());
        let mut both = named("198.51.100.7");
        let mut again = JoinLines::default();
        assert_eq!(
            again
                .update(
                    &[
                        endpoint(HostTransport::Tailscale, "198.51.100.7:49379"),
                        endpoint(HostTransport::Tailscale, "198.51.100.7:49379"),
                    ],
                    &mut both
                )
                .len(),
            1
        );
    }

    #[test]
    fn pairing_code_shows_the_hyphen_and_what_it_is_for() {
        let mut output = Vec::new();
        write_code(&mut output, b"ABCD2345", false).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "  Pairing code:            ABCD-2345   (first LAN join only; expires in 2 min)\n"
        );
        let mut output = Vec::new();
        write_code(&mut output, b"ABCD2345", true).unwrap();
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("New pairing code:        ABCD-2345   (replaces the earlier code"));
    }
}
