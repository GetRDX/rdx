//! The pairing code as a host start shows it, the same on macOS, Windows and Linux: the line
//! to join on this network, the code, and with `--qr` the invitation as a QR code, which names
//! the host's Tailscale route where the host reported one. The interface's code card draws the
//! same QR code (`invitation_qr`).
//!
//! The code's bytes go from the host's invitation straight to the output, and otherwise only
//! into buffers that are wiped when dropped (`Zeroizing`). That holds for a Windows launcher
//! too, which passes its background owner's lines on to its console in such buffers.
use crate::host_banner::{self, JoinLines};
use rdx_control::invitation::{
    qr::{HostQr, QrInvitation, TailscaleRoute},
    Invitation,
};
use rdx_control::{HostEndpoint, HostSnapshot, HostTransport};
use rdx_session::{access::HostKey, SelfDevice};
use std::{
    io::{self, Write},
    sync::atomic::{AtomicBool, Ordering},
};

/// Set by `--qr`. Only the phone app reads the QR invitation, so it is off by default.
static SHOW_QR: AtomicBool = AtomicBool::new(false);

pub fn show_qr() {
    SHOW_QR.store(true, Ordering::Release);
}

/// Whether `--qr` was given: a Windows launcher passes it on to its background owner, and a
/// Linux host looks up what a QR code names only for it.
#[cfg(any(windows, target_os = "linux"))]
pub fn shows_qr() -> bool {
    SHOW_QR.load(Ordering::Acquire)
}

/// `--qr` for a Windows background owner, whose output its launcher passes on to its own
/// console: the QR code is drawn for that console, of the size the launcher found (None when
/// it has none that can draw one), not for the owner's hidden one.
#[cfg(windows)]
pub fn show_qr_for_launcher(console: Option<(u16, u16)>) {
    terminal::relay_to(console);
    show_qr();
}

/// The console on this command's standard output that can draw a QR code, and its size.
#[cfg(windows)]
pub fn console_size() -> Option<(u16, u16)> {
    terminal::console()
}

/// The endpoints of a host's report that a code's QR takes its route from: all of them while
/// the host listens, and none while it starts, stops or has failed. The same rule for the CLI
/// on every platform and for the interface's code card.
pub fn listening_endpoints(snapshot: &HostSnapshot) -> &[HostEndpoint] {
    if snapshot.listener == "listening" {
        &snapshot.endpoints
    } else {
        &[]
    }
}

/// The Tailscale route a code's QR names: the first tailnet IPv4 endpoint the host reported,
/// and this computer's short name there where a segment can carry it (24 bytes at most, a
/// valid label); `this` is asked only when there is such an endpoint. None without one, or
/// when the endpoint is not one a segment names.
pub fn route<'a>(
    endpoints: &[HostEndpoint],
    this: impl FnOnce() -> Option<&'a SelfDevice>,
) -> Option<TailscaleRoute> {
    let address = endpoints
        .iter()
        .find(|endpoint| {
            endpoint.transport == HostTransport::Tailscale && endpoint.address.is_ipv4()
        })?
        .address;
    let name = this().and_then(|device| device.name_for(address.ip()));
    // A name a segment cannot carry is left out, and the address still goes in.
    TailscaleRoute::new(address, name)
        .or_else(|_| TailscaleRoute::new(address, None))
        .ok()
}

/// The invitation as a QR code, with the host's Tailscale route where one is given. A route
/// the code cannot carry is left out: the QR code still pairs on this network, and a failure
/// here would end the hosting that shows the code.
pub fn invitation_qr(
    invitation: &Invitation,
    route: Option<TailscaleRoute>,
) -> io::Result<QrInvitation> {
    let qr = QrInvitation::from_private(invitation)?;
    let Some(route) = route else {
        return Ok(qr);
    };
    // The code is encoded when it is drawn, so one that does not fit is found by measuring it.
    let with_route = QrInvitation::from_private(invitation)?
        .with_tailscale(route)
        .and_then(|with_route| with_route.dimensions().map(|_| with_route));
    Ok(with_route.unwrap_or(qr))
}

/// What a start says above the code-free QR code (`RDX://HOST/1/`).
pub const HOST_CODE_LINE: &str = "  Scan this with the RDX app to join over Tailscale. It holds no pairing code: only a device with an RDX grant gets in.";
/// What a start says in its place, of a host that says it names no key for the RDX app on a
/// phone: one that runs no session without a WebRTC peer, which is all the app joins over
/// Tailscale, or that holds no identity. Every host that holds one signs its answers over
/// Tailscale all the same.
pub const NO_HOST_KEY: &str = "  No QR code to scan: this host names no key that the RDX app could check over Tailscale that it is this computer by.";

/// The code-free QR code a start drew last, or the line it said in its place: for which
/// host, key and route.
#[derive(Clone, PartialEq, Eq)]
pub struct HostCode {
    instance: String,
    key: Option<[u8; 44]>,
    route: TailscaleRoute,
}

/// With `--qr`, under the join lines of a host that listens on no LAN address and so gives no
/// pairing code: the code-free QR code of the key the host that answered with `instance` says
/// it signs with and the Tailscale route `lines` holds for it, or the line that says it sends
/// no key. Drawn once for each host, key and route; nothing for a host whose record of its
/// key is not there yet, or names another host. A code-free QR code pairs nothing: a phone
/// that scans it joins over Tailscale, where the host lets it in by its grant alone.
pub fn write_host_code(
    output: &mut impl Write,
    instance: &str,
    endpoints: &[HostEndpoint],
    lines: &mut JoinLines,
) -> io::Result<()> {
    if !SHOW_QR.load(Ordering::Acquire) {
        return Ok(());
    }
    let qr = Qr::In(terminal::size());
    // A record that cannot be read is tried again by the next report, as one not there yet.
    let record = || installed_record().ok().flatten();
    write_host_code_for(output, instance, endpoints, lines, record, qr)
}

/// What the installed host last said of the key it signs with: None where there is no record,
/// an error where one is there and cannot be read (not this user's alone, or damaged). A run
/// that `RDX_STATE_DIR` isolates reads nothing of the installed RDX.
pub fn installed_record() -> io::Result<Option<HostKey>> {
    if crate::discovery::state_dir_override().is_some() {
        return Ok(None);
    }
    rdx_session::access::host_key()
}

fn write_host_code_for(
    output: &mut impl Write,
    instance: &str,
    endpoints: &[HostEndpoint],
    lines: &mut JoinLines,
    record: impl FnOnce() -> Option<HostKey>,
    qr: Qr,
) -> io::Result<()> {
    let Qr::In(terminal) = qr else {
        return Ok(());
    };
    // A host that listens on this network pairs by its code, whose QR code the start draws.
    let is_on_lan = endpoints
        .iter()
        .any(|endpoint| endpoint.transport == HostTransport::Lan);
    let Some(route) = lines.route_for(instance).filter(|_| !is_on_lan) else {
        lines.host_code = None;
        return Ok(());
    };
    let Some(record) = record().filter(|record| record.instance.as_str() == instance) else {
        return Ok(());
    };
    let code = HostCode {
        instance: instance.to_owned(),
        key: record.key,
        route,
    };
    if lines.host_code.as_ref() == Some(&code) {
        return Ok(());
    }
    match record.key {
        None => writeln!(output, "{NO_HOST_KEY}")?,
        Some(key) => {
            // A route the code cannot carry draws none, and the host's run goes on.
            let Ok(qr) = HostQr::new(&key, route) else {
                return Ok(());
            };
            writeln!(output, "{HOST_CODE_LINE}")?;
            write_drawn(output, qr.dimensions()?, terminal, |output| {
                qr.write(output)
            })?;
        }
    }
    lines.host_code = Some(code);
    output.flush()
}

/// Where a code's QR is drawn: not at all, or in a terminal of this size, None when its size
/// is not known.
enum Qr {
    Off,
    In(Option<(u16, u16)>),
}

/// Writes the code under the join lines already shown: the line for this network when `lines`
/// has not printed it, the code, and with `--qr` its QR code with the route that `lines` holds
/// for the host that gave the invitation.
pub fn write_code(
    output: &mut impl Write,
    invitation: &Invitation,
    replaces: bool,
    lines: &mut JoinLines,
) -> io::Result<()> {
    let qr = if SHOW_QR.load(Ordering::Acquire) {
        Qr::In(terminal::size())
    } else {
        Qr::Off
    };
    write_code_for(output, invitation, replaces, lines, qr)
}

fn write_code_for(
    output: &mut impl Write,
    invitation: &Invitation,
    replaces: bool,
    lines: &mut JoinLines,
    qr: Qr,
) -> io::Result<()> {
    let address = host_banner::join_line(HostTransport::Lan, &invitation.address.ip().to_string());
    if lines.mark(&address) {
        writeln!(output, "{address}")?;
    }
    host_banner::write_code(output, &invitation.code, replaces)?;
    if let Qr::In(terminal) = qr {
        let route = lines.route_for(invitation.instance.as_str());
        write_qr(output, &invitation_qr(invitation, route)?, terminal)?;
    }
    output.flush()
}

/// Draws `qr` where the terminal is large enough for it, and otherwise says how large it must be.
fn write_qr(
    output: &mut impl Write,
    qr: &QrInvitation,
    terminal: Option<(u16, u16)>,
) -> io::Result<()> {
    write_drawn(output, qr.dimensions()?, terminal, |output| {
        qr.write(output)
    })
}

/// Draws a QR code of `dimensions` with `draw` where the terminal is large enough for it, and
/// otherwise says how large it must be.
fn write_drawn<W: Write>(
    output: &mut W,
    (columns, qr_rows): (u16, u16),
    terminal: Option<(u16, u16)>,
    draw: impl FnOnce(&mut W) -> io::Result<()>,
) -> io::Result<()> {
    let rows = qr_rows + 4;
    if terminal.is_some_and(|(width, height)| width >= columns && height >= rows) {
        draw(output)
    } else {
        writeln!(
            output,
            "QR invitation needs a terminal at least {columns} columns by {rows} rows."
        )
    }
}

#[cfg(unix)]
mod terminal {
    /// The size of the terminal on standard output; None where it is not a terminal.
    pub fn size() -> Option<(u16, u16)> {
        let mut size = std::mem::MaybeUninit::<libc::winsize>::zeroed();
        // SAFETY: TIOCGWINSZ writes a `winsize` into `size` and nothing else.
        if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, size.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: the call succeeded, so it filled `size`.
        let size = unsafe { size.assume_init() };
        Some((size.ws_col, size.ws_row))
    }
}

#[cfg(windows)]
mod terminal {
    use std::sync::OnceLock;
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        System::Console::{
            GetConsoleMode, GetConsoleScreenBufferInfo, GetStdHandle, SetConsoleMode,
            CONSOLE_SCREEN_BUFFER_INFO, ENABLE_VIRTUAL_TERMINAL_PROCESSING, STD_OUTPUT_HANDLE,
        },
    };

    /// The launching command's console, for a background owner whose output it passes on.
    static LAUNCHER: OnceLock<Option<(u16, u16)>> = OnceLock::new();

    pub fn relay_to(console: Option<(u16, u16)>) {
        let _ = LAUNCHER.set(console);
    }

    pub fn size() -> Option<(u16, u16)> {
        match LAUNCHER.get() {
            Some(launcher) => *launcher,
            None => console(),
        }
    }

    /// The visible size of the console on standard output, once it takes the escape sequences
    /// that colour the QR code black on white. None where standard output is no console, or a
    /// console that takes no such sequences: a QR code there would print them as text.
    pub fn console() -> Option<(u16, u16)> {
        // SAFETY: GetStdHandle only returns the process's handle, which may be null or invalid.
        let output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        if output.is_null() || output == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut mode = 0;
        // SAFETY: `output` is this process's standard output; the call fails for a non-console.
        if unsafe { GetConsoleMode(output, &mut mode) } == 0 {
            return None;
        }
        let colours = mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
        // SAFETY: as above, on a handle the previous call showed to be a console.
        if mode != colours && unsafe { SetConsoleMode(output, colours) } == 0 {
            return None;
        }
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        // SAFETY: `info` is a valid, writable buffer of the type the call fills.
        if unsafe { GetConsoleScreenBufferInfo(output, &mut info) } == 0 {
            return None;
        }
        let window = info.srWindow;
        let width = u16::try_from(i32::from(window.Right) - i32::from(window.Left) + 1).ok()?;
        let height = u16::try_from(i32::from(window.Bottom) - i32::from(window.Top) + 1).ok()?;
        Some((width, height))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_banner::SelfName;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    use zeroize::Zeroizing;

    const PORT: u16 = rdx_control::PUBLIC_PORT;

    fn tailnet(last: u8) -> SocketAddr {
        SocketAddr::new(Ipv4Addr::new(100, 64, 0, last).into(), PORT)
    }

    fn endpoint(transport: HostTransport, address: SocketAddr) -> HostEndpoint {
        HostEndpoint { transport, address }
    }

    fn device(name: &str, address: SocketAddr) -> SelfDevice {
        SelfDevice {
            name: name.into(),
            addresses: vec![address.ip()],
        }
    }

    fn expected(address: SocketAddr, label: Option<&str>) -> Option<TailscaleRoute> {
        Some(TailscaleRoute::new(address, label).unwrap())
    }

    /// A route as the segment carries it: the address and the label.
    fn parts(route: Option<TailscaleRoute>) -> Option<(SocketAddr, Option<String>)> {
        route.map(|route| (route.address(), route.label().map(str::to_owned)))
    }

    /// The segment is built from what the host reported (spec §1): its first tailnet IPv4
    /// endpoint, never a LAN or IPv6 one, and this computer's MagicDNS short name only where
    /// it is this computer's name for that address and a segment can carry it. No reported
    /// endpoint that a segment names means no segment.
    #[test]
    fn the_route_is_the_first_reported_tailnet_ipv4_endpoint_with_a_name_that_fits() {
        let lan = endpoint(HostTransport::Lan, "192.0.2.20:49379".parse().unwrap());
        let tailnet_v6 = Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 7);
        let v6 = endpoint(
            HostTransport::Tailscale,
            SocketAddr::new(tailnet_v6.into(), PORT),
        );
        let first = endpoint(HostTransport::Tailscale, tailnet(7));
        let second = endpoint(HostTransport::Tailscale, tailnet(8));
        let reported = [lan.clone(), v6.clone(), first, second];
        let longest = "a-very-long-host-name-24";
        for (this, label) in [
            (Some(device("studio", tailnet(7))), Some("studio")),
            (Some(device(longest, tailnet(7))), Some(longest)),
            // Too long, not a label, or this computer's name for another address.
            (Some(device(&format!("{longest}5"), tailnet(7))), None),
            (Some(device("Studio", tailnet(7))), None),
            (Some(device("studio-", tailnet(7))), None),
            (Some(device("studio", tailnet(8))), None),
            (None, None),
        ] {
            assert_eq!(
                parts(route(&reported, || this.as_ref())),
                parts(expected(tailnet(7), label)),
                "{this:?}"
            );
        }
        let other_port = endpoint(
            HostTransport::Tailscale,
            SocketAddr::new(tailnet(7).ip(), 24800),
        );
        let this = device("studio", tailnet(7));
        for unnamed in [&[lan, v6][..], &[], &[other_port]] {
            assert!(route(unnamed, || Some(&this)).is_none());
        }
    }

    fn invitation(instance: &str) -> Invitation {
        let mut host_key = vec![
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        host_key.extend([7; 32]);
        Invitation {
            instance: instance.parse().unwrap(),
            nonce: "b".repeat(64),
            pairing_instance: [3; 16],
            // A host invites only to a private IPv4 address of its own.
            address: SocketAddr::new(Ipv4Addr::new(10, 0, 0, 10).into(), PORT),
            host_key,
            code: *b"ABCD2345",
            expires_after_seconds: 120,
        }
    }

    fn written(invitation: &Invitation, lines: &mut JoinLines, qr: Qr) -> Zeroizing<Vec<u8>> {
        let mut output = Zeroizing::new(Vec::new());
        write_code_for(&mut *output, invitation, false, lines, qr).unwrap();
        output
    }

    /// What a terminal is sent for `qr`: the code lines, then the QR code.
    fn code_then(invitation: &Invitation, qr: &QrInvitation) -> Zeroizing<Vec<u8>> {
        let mut text = Zeroizing::new(Vec::new());
        let address = invitation.address.ip().to_string();
        let join = host_banner::join_line(HostTransport::Lan, &address);
        writeln!(text, "{join}").unwrap();
        host_banner::write_code(&mut *text, b"ABCD2345", false).unwrap();
        qr.write(&mut *text).unwrap();
        text
    }

    /// `--qr` draws the invitation under its code, with the Tailscale route of the snapshot
    /// that the host which gave the invitation reported last. A route another host reported
    /// is not this host's, and a host that stopped reporting one has none.
    #[test]
    fn the_qr_under_the_code_names_the_route_its_own_host_reported_last() {
        let host = "a".repeat(64);
        let mut names = SelfName::fixed(Some(device("studio", tailnet(7))));
        let reported = [endpoint(HostTransport::Tailscale, tailnet(7))];
        let large = Qr::In(Some((200, 100)));
        let invitation = invitation(&host);
        let with_route = invitation_qr(&invitation, expected(tailnet(7), Some("studio"))).unwrap();
        let without = invitation_qr(&invitation, None).unwrap();

        let mut lines = JoinLines::default();
        lines.observe_route(&host, &reported, &mut names);
        let shown = written(&invitation, &mut lines, large);
        assert!(
            shown == code_then(&invitation, &with_route),
            "not the reported route"
        );

        let mut other = JoinLines::default();
        other.observe_route(&"c".repeat(64), &reported, &mut names);
        let large = Qr::In(Some((200, 100)));
        let shown = written(&invitation, &mut other, large);
        assert!(
            shown == code_then(&invitation, &without),
            "another host's route"
        );

        let mut gone = JoinLines::default();
        gone.observe_route(&host, &reported, &mut names);
        gone.observe_route(&host, &[], &mut names);
        let large = Qr::In(Some((200, 100)));
        let shown = written(&invitation, &mut gone, large);
        assert!(
            shown == code_then(&invitation, &without),
            "a route no longer reported"
        );
    }

    /// A route the QR code cannot carry (a host names only an IPv4 one) is left out, and the
    /// code is drawn without it: a route never costs the code its QR, nor the host its run.
    #[test]
    fn a_route_the_qr_cannot_carry_leaves_the_qr_without_it() {
        let invitation = invitation(&"a".repeat(64));
        let tailnet_v6 = Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 7);
        let route = TailscaleRoute::new(SocketAddr::new(tailnet_v6.into(), PORT), None).unwrap();
        let drawn = |route| {
            let mut text = Zeroizing::new(Vec::new());
            invitation_qr(&invitation, route)
                .unwrap()
                .write(&mut *text)
                .unwrap();
            text
        };
        assert!(drawn(Some(route)) == drawn(None));
    }

    fn key() -> [u8; 44] {
        invitation(&"a".repeat(64))
            .host_key
            .as_slice()
            .try_into()
            .unwrap()
    }

    fn record(instance: &str, key: Option<[u8; 44]>) -> Option<HostKey> {
        Some(HostKey {
            instance: instance.parse().unwrap(),
            key,
        })
    }

    /// What `write_host_code_for` writes, for a large terminal and a record that `record` gives.
    fn host_code_written(
        instance: &str,
        endpoints: &[HostEndpoint],
        lines: &mut JoinLines,
        record: Option<HostKey>,
    ) -> String {
        let mut output = Vec::new();
        let large = Qr::In(Some((200, 100)));
        write_host_code_for(&mut output, instance, endpoints, lines, || record, large).unwrap();
        String::from_utf8(output).unwrap()
    }

    /// With `--qr`, a host that listens on Tailscale and on no LAN address, and so gives no
    /// pairing code, gets the code-free QR code of the key its own record names and the route
    /// it reported (decision 4), once. A record of another host, a host that also listens on
    /// this network and one with no route draw none; a host that comes back off this network
    /// draws it again.
    #[test]
    fn a_host_on_no_lan_address_draws_the_code_free_qr_of_its_own_key_and_route_once() {
        let host = "a".repeat(64);
        let mut names = SelfName::fixed(Some(device("studio", tailnet(7))));
        let tailscale = [endpoint(HostTransport::Tailscale, tailnet(7))];
        let route = TailscaleRoute::new(tailnet(7), Some("studio")).unwrap();
        let mut drawn = Vec::new();
        writeln!(drawn, "{HOST_CODE_LINE}").unwrap();
        HostQr::new(&key(), route)
            .unwrap()
            .write(&mut drawn)
            .unwrap();
        let drawn = String::from_utf8(drawn).unwrap();

        let mut lines = JoinLines::default();
        lines.observe_route(&host, &tailscale, &mut names);
        let ours = || record(&host, Some(key()));
        assert_eq!(
            host_code_written(&host, &tailscale, &mut lines, ours()),
            drawn
        );
        assert_eq!(host_code_written(&host, &tailscale, &mut lines, ours()), "");

        let other = record(&"c".repeat(64), Some(key()));
        let mut fresh = JoinLines::default();
        fresh.observe_route(&host, &tailscale, &mut names);
        assert_eq!(host_code_written(&host, &tailscale, &mut fresh, other), "");
        // A record that is not saved yet draws nothing, and is tried again with the next
        // report: drawn once it is there, and not again.
        assert_eq!(host_code_written(&host, &tailscale, &mut fresh, None), "");
        assert_eq!(
            host_code_written(&host, &tailscale, &mut fresh, ours()),
            drawn
        );
        assert_eq!(host_code_written(&host, &tailscale, &mut fresh, ours()), "");

        let lan_address = SocketAddr::new(Ipv4Addr::new(10, 0, 0, 10).into(), PORT);
        let lan = endpoint(HostTransport::Lan, lan_address);
        let both = [tailscale[0].clone(), lan];
        assert_eq!(host_code_written(&host, &both, &mut lines, ours()), "");
        assert_eq!(
            host_code_written(&host, &tailscale, &mut lines, ours()),
            drawn
        );

        let mut unrouted = JoinLines::default();
        unrouted.observe_route(&host, &[], &mut names);
        assert_eq!(host_code_written(&host, &[], &mut unrouted, ours()), "");
    }

    /// A host whose own record says that it sends no key over Tailscale is said to, once,
    /// in place of a code a phone could not check. Without `--qr` nothing is read or said.
    #[test]
    fn a_host_that_says_it_sends_no_key_is_said_to_in_place_of_the_code() {
        let host = "a".repeat(64);
        let mut names = SelfName::fixed(None);
        let tailscale = [endpoint(HostTransport::Tailscale, tailnet(7))];
        let mut lines = JoinLines::default();
        lines.observe_route(&host, &tailscale, &mut names);
        let none = || record(&host, None);
        let said = format!("{NO_HOST_KEY}\n");
        assert_eq!(
            host_code_written(&host, &tailscale, &mut lines, none()),
            said
        );
        assert_eq!(host_code_written(&host, &tailscale, &mut lines, none()), "");

        let mut output = Vec::new();
        let unread = || -> Option<HostKey> { panic!("read without --qr") };
        write_host_code_for(&mut output, &host, &tailscale, &mut lines, unread, Qr::Off).unwrap();
        assert!(output.is_empty());
    }

    /// A terminal too small for the QR code, or one whose size is unknown, gets the size it
    /// needs in its place, and the code above it all the same.
    #[test]
    fn a_terminal_too_small_for_the_qr_is_told_the_size_it_needs() {
        let invitation = invitation(&"a".repeat(64));
        let (columns, rows) = invitation_qr(&invitation, None)
            .unwrap()
            .dimensions()
            .unwrap();
        for terminal in [
            None,
            Some((columns - 1, rows + 4)),
            Some((columns, rows + 3)),
        ] {
            let text = written(&invitation, &mut JoinLines::default(), Qr::In(terminal));
            let text = String::from_utf8_lossy(&text);
            assert!(text.contains("ABCD-2345"), "{terminal:?}");
            assert!(
                text.ends_with(&format!(
                    "QR invitation needs a terminal at least {columns} columns by {} rows.\n",
                    rows + 4
                )),
                "{terminal:?}"
            );
        }
    }
}
