//! Sockets (§5.3), socket errors (§5.16), thread priority and the waiter the protocol threads sleep in.
//!
//! Every protocol thread waits in a `Waiter`: the socket's readability, a wake from another thread, or a deadline
//! with microsecond resolution. Apple targets use kqueue (`EVFILT_READ`, `EVFILT_USER`, a timespec timeout), other
//! Unix (Linux, Android) `ppoll` over the socket and an eventfd, Windows `WaitForMultipleObjects` over a
//! `WSAEventSelect` event, a wake event and a `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` timer.

use std::io;
use std::net::{IpAddr, SocketAddr};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use crate::consts::{SECOND, SEND_RETRY_WAIT};

/// IP Explicit Congestion Notification codepoint (RFC 3168 / RFC 9331).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Ecn {
    #[default]
    NotEct = 0,
    Ect1 = 1,
    Ect0 = 2,
    Ce = 3,
}

impl Ecn {
    /// Extracts the low two ECN bits from an IPv4 TOS or IPv6 Traffic Class byte.
    #[inline]
    pub const fn from_tos(tos: u8) -> Self {
        match tos & 0x03 {
            1 => Self::Ect1,
            2 => Self::Ect0,
            3 => Self::Ce,
            _ => Self::NotEct,
        }
    }
}

/// Enables or disables outgoing `ECT(1)` (RFC 9331 L4S) marking on a host video socket.
/// Best-effort: returns false if the OS refuses the option.
pub(crate) fn set_ect1(socket: &Socket, is_ipv4: bool, enabled: bool) -> bool {
    platform::set_ect1(socket, is_ipv4, enabled)
}

/// §5.16 classes of a failed send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendErrorClass {
    /// Local queue overflow: ENOBUFS, EAGAIN/EWOULDBLOCK, WSAENOBUFS, WSAEWOULDBLOCK.
    Overflow,
    /// EHOSTUNREACH, ENETUNREACH, EHOSTDOWN, ENETDOWN (and the Windows equivalents).
    Unreachable,
    /// EINTR, ECONNREFUSED, WSAEINTR, WSAECONNRESET.
    Temporary,
    /// EADDRNOTAVAIL, WSAEADDRNOTAVAIL.
    AddressGone,
    /// EMSGSIZE, WSAEMSGSIZE.
    TooLarge,
    /// A connected socket, the macOS host's or the viewer's: an errno XNU also sets from an ICMP error that quotes
    /// the socket's 4-tuple, which anyone who can guess the tuple can forge. XNU reports a pending one once, to the
    /// next call, instead of sending, so the datagram is retried at once (§5.16). `is_too_large` marks EMSGSIZE.
    Icmp {
        is_too_large: bool,
    },
    /// The retry of an `Icmp` error failed with one too, other than the local MTU: the datagram is dropped, and it
    /// counts toward SEND_ERROR_FAIL only once consent lapses (§5.16).
    IcmpDropped,
    Other,
}

impl SendErrorClass {
    pub fn is_retryable(self) -> bool {
        !matches!(self, Self::TooLarge | Self::IcmpDropped | Self::Other)
    }

    /// A pending ICMP error is retried at once: reporting it cleared it.
    fn waits_before_retry(self) -> bool {
        !matches!(self, Self::Icmp { .. })
    }

    /// The class of the retry's error. XNU reports a pending ICMP error only once, so EMSGSIZE on the immediate retry
    /// of an `Icmp` error is the local MTU; after the 0.5 ms wait of another error it is an ICMP error that arrived
    /// meanwhile, and every other `Icmp` error on a retry is dropped too (§5.16).
    fn on_retry(self, first: Self) -> Self {
        match self {
            Self::Icmp { is_too_large: true } if matches!(first, Self::Icmp { .. }) => {
                Self::TooLarge
            }
            Self::Icmp { .. } => Self::IcmpDropped,
            other => other,
        }
    }
}

#[cfg(unix)]
pub(crate) fn classify(code: i32) -> SendErrorClass {
    match code {
        // EWOULDBLOCK equals EAGAIN on macOS and Linux.
        libc::ENOBUFS | libc::EAGAIN => SendErrorClass::Overflow,
        libc::EHOSTUNREACH | libc::ENETUNREACH | libc::EHOSTDOWN | libc::ENETDOWN => {
            SendErrorClass::Unreachable
        }
        libc::EINTR | libc::ECONNREFUSED => SendErrorClass::Temporary,
        libc::EADDRNOTAVAIL => SendErrorClass::AddressGone,
        libc::EMSGSIZE => SendErrorClass::TooLarge,
        _ => SendErrorClass::Other,
    }
}

#[cfg(windows)]
pub(crate) fn classify(code: i32) -> SendErrorClass {
    use windows_sys::Win32::Networking::WinSock::*;
    match code {
        WSAENOBUFS | WSAEWOULDBLOCK => SendErrorClass::Overflow,
        WSAEHOSTUNREACH | WSAENETUNREACH | WSAENETDOWN => SendErrorClass::Unreachable,
        WSAEINTR | WSAECONNRESET => SendErrorClass::Temporary,
        WSAEADDRNOTAVAIL => SendErrorClass::AddressGone,
        WSAEMSGSIZE => SendErrorClass::TooLarge,
        _ => SendErrorClass::Other,
    }
}

/// The viewer's class of a failed send on its connected socket (§5.16). An errno an ICMP error can raise that the
/// table makes fatal (EMSGSIZE, ENOPROTOOPT) is `Icmp`, as on the host's connected socket: anyone who can quote the
/// socket's 4-tuple can forge one, so it is retried at once, and only EMSGSIZE on that retry, the local MTU, fails
/// the attempt. The ICMP errnos the table already retries keep their classes: the viewer's reopen after
/// UNREACHABLE_REOPEN reads `Unreachable` (§6.3), and liveness ends an attempt whose host refuses.
pub(crate) fn viewer_send_class(code: Option<i32>) -> SendErrorClass {
    let Some(code) = code else {
        return SendErrorClass::Other;
    };
    let class = classify(code);
    match icmp_class(code) {
        Some(icmp) if !class.is_retryable() => icmp,
        _ => class,
    }
}

/// The host's class of a failed send (§5.16): on a connected socket an errno an ICMP error can raise is `Icmp`,
/// everything else as `classify`. The unconnected listener never receives ICMP errors.
pub(crate) fn host_send_class(code: Option<i32>, connected: bool) -> SendErrorClass {
    match code {
        Some(code) if connected => icmp_class(code).unwrap_or_else(|| classify(code)),
        Some(code) => classify(code),
        None => SendErrorClass::Other,
    }
}

/// XNU's `udp_ctlinput` and `udp6_ctlinput` set these on the connected socket an ICMP error quotes: the union of
/// `inetctlerrmap` (bsd/netinet/ip_input.c) and `inet6ctlerrmap` (bsd/netinet6/ip6_input.c), for port unreachable,
/// parameter problem, host or net unreachable, time exceeded, and fragmentation needed or packet too big.
#[cfg(unix)]
fn icmp_class(code: i32) -> Option<SendErrorClass> {
    match code {
        libc::EMSGSIZE => Some(SendErrorClass::Icmp { is_too_large: true }),
        libc::ECONNREFUSED
        | libc::ENOPROTOOPT
        | libc::EHOSTUNREACH
        | libc::ENETUNREACH
        | libc::EHOSTDOWN => Some(SendErrorClass::Icmp {
            is_too_large: false,
        }),
        _ => None,
    }
}

/// Winsock reports an ICMP port unreachable on a connected socket as a reset or refusal. Windows hosts never
/// connect (§5.3); the viewer's socket does, and retries a refusal at once (`viewer_send_class`).
#[cfg(windows)]
fn icmp_class(code: i32) -> Option<SendErrorClass> {
    use windows_sys::Win32::Networking::WinSock::{WSAECONNREFUSED, WSAECONNRESET};
    (code == WSAECONNREFUSED || code == WSAECONNRESET).then_some(SendErrorClass::Icmp {
        is_too_large: false,
    })
}

/// What happened to one datagram: the errors seen (first try, retry) and whether it went out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SendReport {
    pub errors: [Option<SendErrorClass>; 2],
    pub delivered: bool,
}

impl SendReport {
    pub fn ok() -> Self {
        Self {
            errors: [None, None],
            delivered: true,
        }
    }

    pub fn final_error(&self) -> Option<SendErrorClass> {
        if self.delivered {
            None
        } else {
            self.errors[1].or(self.errors[0])
        }
    }
}

/// One try that never waits for room (the Direct audio design, §4.5): only a pending ICMP error, which reporting it
/// cleared, is retried, at once (§5.16). A full socket buffer is `Overflow`, and the datagram is dropped.
pub(crate) fn send_once(
    mut attempt: impl FnMut() -> Result<(), SendErrorClass>,
) -> Result<(), SendErrorClass> {
    match attempt() {
        Err(SendErrorClass::Icmp { .. }) => attempt(),
        sent => sent,
    }
}

/// §5.16: a retryable error waits 0.5 ms (a pending ICMP error none) and retries once; a second failure drops the
/// datagram.
pub(crate) fn send_with_retry(
    mut attempt: impl FnMut() -> Result<(), SendErrorClass>,
    wait: impl Fn(i64),
) -> SendReport {
    match attempt() {
        Ok(()) => SendReport::ok(),
        Err(first) if first.is_retryable() => {
            if first.waits_before_retry() {
                wait(SEND_RETRY_WAIT);
            }
            match attempt() {
                Ok(()) => SendReport {
                    errors: [Some(first), None],
                    delivered: true,
                },
                Err(second) => SendReport {
                    errors: [Some(first), Some(second.on_retry(first))],
                    delivered: false,
                },
            }
        }
        Err(first) => SendReport {
            errors: [Some(first), None],
            delivered: false,
        },
    }
}

/// CPU time of the calling thread, microseconds (§16.5 CPU per thread).
#[cfg(all(unix, any(test, feature = "sim")))]
pub(crate) fn thread_cpu_us() -> Option<i64> {
    let mut spec = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes the calling thread's CPU clock into a valid timespec.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut spec) };
    let cpu = std::time::Duration::new(spec.tv_sec as u64, spec.tv_nsec as u32);
    (status == 0).then_some(cpu.as_micros() as i64)
}

/// CPU time of the calling thread, microseconds (§16.5 CPU per thread).
#[cfg(all(windows, any(test, feature = "sim")))]
pub(crate) fn thread_cpu_us() -> Option<i64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    let zero = || FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero(), zero(), zero(), zero());
    // SAFETY: queries the calling thread's times into four valid FILETIMEs.
    let ok = unsafe {
        GetThreadTimes(
            GetCurrentThread(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    (ok != 0).then(|| ((ticks(kernel) + ticks(user)) / 10) as i64)
}

/// Sleeps (short waits spin) for `us` microseconds.
pub(crate) fn pause_us(us: i64) {
    let deadline = crate::now_us() + us;
    if us > crate::consts::SPIN_BELOW {
        std::thread::sleep(std::time::Duration::from_micros(
            (us - crate::consts::SPIN_BELOW) as u64,
        ));
    }
    while crate::now_us() < deadline {
        std::hint::spin_loop();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Host,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    HostVoice,
    Viewer,
}

const KIB: usize = 1024;
const MIB: usize = 1024 * 1024;
/// Host UDP send buffer (512 KiB): bounded so OS/Wi-Fi queues cannot hide congestion from the pacer
/// while still absorbing a full keyframe burst.
const HOST_SEND_BUFFER: usize = 512 * KIB;

/// The host's listener: bound to (target, preferred port) without address reuse, falling back to an ephemeral port
/// when allowed (§3.9). On macOS it then lets sockets that ask for SO_REUSEPORT bind beside it, for the attempt's
/// connected sockets (§5.3); a bind without that option still fails.
pub(crate) fn bind_host(
    address: IpAddr,
    port: u16,
    ephemeral_fallback: bool,
) -> io::Result<Socket> {
    match bind_host_once(address, port) {
        Ok(socket) => Ok(socket),
        Err(error)
            if error.kind() == io::ErrorKind::AddrInUse && ephemeral_fallback && port != 0 =>
        {
            bind_host_once(address, 0)
        }
        Err(error) => Err(error),
    }
}

/// How often a set of listeners looks for one free ephemeral port that every address can take.
const SHARED_PORT_TRIES: usize = 4;

/// The listeners of a version 2 attempt: one per address, all on one port, since DM_ANSWER names one. The
/// preferred port when no address finds it in use. When one does, every listener moves to one ephemeral port
/// together where the fallback is allowed, and none is bound where it is not (§3.9): the port is never held
/// on some of the addresses while something else holds it on another. An address that cannot be bound for
/// another reason (it went away since the list was sent) gets no listener. Empty when none binds.
pub(crate) fn bind_host_set(
    addresses: &[IpAddr],
    port: u16,
    ephemeral_fallback: bool,
) -> Vec<(IpAddr, Socket)> {
    if port != 0 {
        let (bound, in_use) = bind_each(addresses, port);
        if !in_use {
            return bound;
        }
        if !ephemeral_fallback {
            return Vec::new();
        }
    }
    // An ephemeral port that is free on one address can be taken on another: look again a few times.
    for _ in 0..SHARED_PORT_TRIES {
        let (bound, in_use) = bind_ephemeral(addresses);
        if !in_use {
            return bound;
        }
    }
    Vec::new()
}

/// One listener per address on `port`, and whether any address found the port in use.
fn bind_each(addresses: &[IpAddr], port: u16) -> (Vec<(IpAddr, Socket)>, bool) {
    let mut bound = Vec::with_capacity(addresses.len());
    let mut in_use = false;
    for address in addresses {
        match bind_host_once(*address, port) {
            Ok(socket) => bound.push((*address, socket)),
            Err(error) => in_use |= error.kind() == io::ErrorKind::AddrInUse,
        }
    }
    (bound, in_use)
}

/// The first address that binds takes an ephemeral port and the others bind that very port.
fn bind_ephemeral(addresses: &[IpAddr]) -> (Vec<(IpAddr, Socket)>, bool) {
    for (index, address) in addresses.iter().enumerate() {
        let Ok(first) = bind_host_once(*address, 0) else {
            continue;
        };
        let Some(port) = bound_port(&first) else {
            continue;
        };
        let (mut bound, in_use) = bind_each(&addresses[index + 1..], port);
        bound.insert(0, (*address, first));
        return (bound, in_use);
    }
    (Vec::new(), false)
}

/// One more listener for a running attempt, on the port its others hold.
pub(crate) fn bind_host_at(address: IpAddr, port: u16) -> io::Result<Socket> {
    bind_host_once(address, port)
}

pub(crate) fn bound_port(socket: &Socket) -> Option<u16> {
    Some(socket.local_addr().ok()?.as_socket()?.port())
}

fn bind_host_once(address: IpAddr, port: u16) -> io::Result<Socket> {
    let socket = new_udp(address)?;
    platform::before_bind(&socket)?;
    socket.bind(&SockAddr::from(SocketAddr::new(address, port)))?;
    platform::after_bind(&socket);
    configure(&socket, address, Role::Host);
    Ok(socket)
}

/// macOS host (§5.3): a socket on the listener's exact address and port, not yet connected. Until it is connected
/// the kernel may hand it datagrams meant for the listener.
#[cfg(target_os = "macos")]
pub(crate) fn bind_beside(local: SocketAddr) -> io::Result<Socket> {
    let socket = new_udp(local.ip())?;
    socket.set_reuse_port(true)?;
    socket.bind(&SockAddr::from(local))?;
    configure(&socket, local.ip(), Role::Host);
    Ok(socket)
}

/// macOS host (§5.3): a socket connected to the validated `peer`, on the listener's exact `local` address and port.
/// The kernel hands it the peer's datagrams and the listener everyone else's; send() on it skips the per-datagram
/// route lookup of an unconnected sendto.
#[cfg(target_os = "macos")]
pub(crate) fn connect_host(local: SocketAddr, peer: SocketAddr) -> io::Result<Socket> {
    let socket = bind_beside(local)?;
    socket.connect(&SockAddr::from(peer))?;
    Ok(socket)
}

/// macOS host voice socket: connected to `peer` on the same `(local_ip, host_port)` 4-tuple as the video socket,
/// tagged `NET_SERVICE_TYPE_VO` so AUDIO / HOST_ACK / GRANT take Wi-Fi WMM Voice (`AC_VO`) and avoid XNU `sblock`
/// contention with video bursts while remaining 100% wire-compatible with the viewer's connected socket.
#[cfg(target_os = "macos")]
pub(crate) fn connect_host_voice(local: SocketAddr, peer: SocketAddr) -> io::Result<Socket> {
    let socket = new_udp(local.ip())?;
    socket.set_reuse_port(true)?;
    socket.bind(&SockAddr::from(local))?;
    configure(&socket, local.ip(), Role::HostVoice);
    socket.connect(&SockAddr::from(peer))?;
    Ok(socket)
}

/// The viewer's socket: connected to the host without an explicit bind (§5.3).
pub(crate) fn connect_viewer(target: SocketAddr) -> io::Result<Socket> {
    let socket = new_udp(target.ip())?;
    socket.connect(&SockAddr::from(target))?;
    configure(&socket, target.ip(), Role::Viewer);
    Ok(socket)
}

/// A version 2 viewer's socket for one offered address: connected like any other, and kept only when the system
/// would send from `local`, the address the entry was found eligible for. A socket that reports another local
/// address would reach the host by another route (through a tunnel, say, to an address taken for an on-link
/// one), so it is refused before anything is sent on it.
///
/// With `interface`, for an address a router stands before, the socket is bound to the interface of that index
/// before it is connected. The local address alone does not say which interface a datagram leaves through (a
/// tunnel that carries the address's family without holding an address of it leaves the socket a card's
/// address), and a route can change under an open socket; a bound socket sends through its interface or not at
/// all. Where a socket cannot be bound so, there is no such socket.
pub(crate) fn connect_viewer_from(
    target: SocketAddr,
    local: IpAddr,
    interface: Option<u32>,
) -> io::Result<Socket> {
    let socket = new_udp(target.ip())?;
    if let Some(index) = interface {
        bind_to_interface(&socket, target.ip(), index)?;
    }
    socket.connect(&SockAddr::from(target))?;
    configure(&socket, target.ip(), Role::Viewer);
    let from = socket.local_addr()?.as_socket().map(|address| address.ip());
    if from != Some(local) {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "the socket would send from another local address",
        ));
    }
    Ok(socket)
}

/// Binds `socket` to the interface with the system's index `index`: `IP_BOUND_IF` or `IPV6_BOUND_IF`, by the
/// family of `address`. Index 0 names no interface.
#[cfg(target_vendor = "apple")]
fn bind_to_interface(socket: &Socket, address: IpAddr, index: u32) -> io::Result<()> {
    let index = std::num::NonZeroU32::new(index)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no interface has index 0"))?;
    match address {
        IpAddr::V4(_) => socket.bind_device_by_index_v4(Some(index)),
        IpAddr::V6(_) => socket.bind_device_by_index_v6(Some(index)),
    }
}

/// No socket is bound to an interface by its index here, so an entry that needs one is not used.
#[cfg(not(target_vendor = "apple"))]
fn bind_to_interface(_socket: &Socket, _address: IpAddr, _index: u32) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "a socket cannot be bound to an interface on this platform",
    ))
}

fn new_udp(address: IpAddr) -> io::Result<Socket> {
    let domain = if address.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    if address.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    Ok(socket)
}

/// Don't-fragment, buffers and the service class. Failures here are counted by the caller's stats only through
/// behaviour: an option the platform refuses leaves the default (§5.3).
fn configure(socket: &Socket, address: IpAddr, role: Role) {
    platform::dont_fragment(socket, address.is_ipv4());
    match role {
        Role::Host | Role::HostVoice => {
            let _ = socket.set_send_buffer_size(HOST_SEND_BUFFER);
            let _ = socket.set_recv_buffer_size(MIB);
        }
        Role::Viewer => {
            for size in [8 * MIB, 4 * MIB, 2 * MIB] {
                if socket.set_recv_buffer_size(size).is_ok() {
                    break;
                }
            }
            let _ = socket.set_send_buffer_size(MIB);
        }
    }
    platform::service_class(socket, address.is_ipv4(), role);
    platform::after_create(socket, address.is_ipv4(), role);
}

/// The viewer's send of one datagram on its connected socket, the attempt's or a probe's (§5.16 viewer classes).
pub(crate) fn send_viewer(socket: &Socket, bytes: &[u8]) -> Result<(), SendErrorClass> {
    send_raw(socket, bytes, None).map_err(|error| viewer_send_class(error.raw_os_error()))
}

/// The host's send of one datagram; `None` destination for a connected socket (§5.16 host classes).
pub(crate) fn send_host(
    socket: &Socket,
    bytes: &[u8],
    destination: Option<&SockAddr>,
) -> Result<(), SendErrorClass> {
    send_raw(socket, bytes, destination)
        .map_err(|error| host_send_class(error.raw_os_error(), destination.is_none()))
}

/// `send_host` that never waits for room in the socket's buffer or the interface queue: a full one is `Overflow` at
/// once (the Direct audio design, §4.5). It is not let wait for nothing, though: a macOS host's send waits for the
/// socket's own send lock, which a send on another thread holds for one datagram (`platform::SEND_NOW_FLAGS`). A
/// Windows host socket is nonblocking already, since its receive waiter watches it.
pub(crate) fn send_host_now(
    socket: &Socket,
    bytes: &[u8],
    destination: Option<&SockAddr>,
) -> Result<(), SendErrorClass> {
    let flags = platform::SEND_NOW_FLAGS;
    match destination {
        Some(destination) => socket.send_to_with_flags(bytes, destination, flags),
        None => socket.send_with_flags(bytes, flags),
    }
    .map(|_| ())
    .map_err(|error| host_send_class(error.raw_os_error(), destination.is_none()))
}

/// Sends a burst of host datagrams in one platform batch where supported (`sendmmsg` on Linux/Android)
/// or a tight single-lock loop elsewhere. When `ect1` is true on Windows, marks each datagram with
/// per-packet `WSASendMsg` (`IP_ECN` / `IPV6_ECN = 1`); on Unix platforms outgoing ECT(1) is set at
/// the socket level via `set_ect1`. Returns `(sent_count, error_on_next)`.
pub(crate) fn send_host_batch(
    socket: &Socket,
    packets: &[&[u8]],
    destination: Option<&SockAddr>,
    #[cfg_attr(not(windows), allow(unused_variables))] ect1: bool,
) -> (usize, Option<SendErrorClass>) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    return platform::send_host_batch(socket, packets, destination);
    #[cfg(windows)]
    {
        let mut sent = 0;
        for packet in packets {
            match send_host_ect1(socket, packet, destination, ect1) {
                Ok(()) => sent += 1,
                Err(error) => return (sent, Some(error)),
            }
        }
        (sent, None)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
    {
        let mut sent = 0;
        for packet in packets {
            match send_host(socket, packet, destination) {
                Ok(()) => sent += 1,
                Err(error) => return (sent, Some(error)),
            }
        }
        (sent, None)
    }
}

/// Host send with optional per-packet ECT(1) marking on Windows (`WSASendMsg`), falling back to
/// plain `send_host` elsewhere or when `ect1` is false.
pub(crate) fn send_host_ect1(
    socket: &Socket,
    bytes: &[u8],
    destination: Option<&SockAddr>,
    #[cfg_attr(not(windows), allow(unused_variables))] ect1: bool,
) -> Result<(), SendErrorClass> {
    #[cfg(windows)]
    if ect1 {
        return platform::send_host_ect1(socket, bytes, destination);
    }
    send_host(socket, bytes, destination)
}

/// Host send tagged DSCP EF (`0xb8`, voice / Expedited Forwarding) on Windows (`WSASendMsg`) and
/// Linux/Android (`sendmsg`), falling back transparently to `send_host` on macOS (which uses a
/// dedicated `NET_SERVICE_TYPE_VO` socket) or kernels that reject the per-packet control message.
pub(crate) fn send_host_voice(
    socket: &Socket,
    bytes: &[u8],
    destination: Option<&SockAddr>,
) -> Result<(), SendErrorClass> {
    #[cfg(any(windows, target_os = "linux", target_os = "android"))]
    return platform::send_host_voice(socket, bytes, destination, 0);
    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    send_host(socket, bytes, destination)
}

/// Nonblocking variant of [`send_host_voice`] for AUDIO (`MSG_DONTWAIT` on Linux; Windows sockets
/// are nonblocking already).
pub(crate) fn send_host_voice_now(
    socket: &Socket,
    bytes: &[u8],
    destination: Option<&SockAddr>,
) -> Result<(), SendErrorClass> {
    #[cfg(any(windows, target_os = "linux", target_os = "android"))]
    return platform::send_host_voice(socket, bytes, destination, platform::SEND_NOW_FLAGS);
    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    send_host_now(socket, bytes, destination)
}

/// Reusable receive batch for `receive_batch` (`recvmmsg` on Linux/Android, single-packet wrapper elsewhere).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) const RECV_BATCH_MAX: usize = 32;

pub(crate) struct RecvBatch {
    bufs: Vec<u8>,
    stride: usize,
    items: Vec<RecvBatchItem>,
}

#[derive(Clone, Copy)]
pub(crate) struct RecvBatchItem {
    pub slot: usize,
    pub length: usize,
    pub kernel_us: Option<i64>,
    pub ecn: Ecn,
    pub oversize: bool,
}

pub(crate) enum RecvBatchStep {
    /// Zero or more packets dequeued into `batch`; call `batch.items()` to read them.
    Packets(usize),
    Empty,
    Temporary,
    Failed,
}

impl RecvBatch {
    pub(crate) fn new(slot_len: usize) -> Self {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let slots = RECV_BATCH_MAX;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let slots = 1;
        Self {
            bufs: vec![0u8; slots * slot_len],
            stride: slot_len,
            items: Vec::with_capacity(slots),
        }
    }

    pub(crate) fn items(&self) -> &[RecvBatchItem] {
        &self.items
    }

    #[cfg(any(test, feature = "impair"))]
    pub(crate) fn payload(&self, item: &RecvBatchItem) -> &[u8] {
        let start = item.slot * self.stride;
        &self.bufs[start..start + item.length]
    }

    pub(crate) fn payload_mut(&mut self, item: RecvBatchItem) -> &mut [u8] {
        let start = item.slot * self.stride;
        &mut self.bufs[start..start + item.length]
    }
}

pub(crate) fn receive_batch(socket: &Socket, batch: &mut RecvBatch) -> RecvBatchStep {
    batch.items.clear();
    #[cfg(any(target_os = "linux", target_os = "android"))]
    return platform::receive_batch(socket, batch);
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let stride = batch.stride;
        #[cfg(windows)]
        let step = platform::receive_with_ecn(socket, &mut batch.bufs[..stride]);
        #[cfg(not(windows))]
        let step = receive(socket, &mut batch.bufs[..stride]);
        match step {
            Received::Datagram {
                length,
                source: _,
                kernel_us,
                ecn,
            } => {
                batch.items.push(RecvBatchItem {
                    slot: 0,
                    length,
                    kernel_us,
                    ecn,
                    oversize: false,
                });
                RecvBatchStep::Packets(1)
            }
            Received::Oversize => {
                batch.items.push(RecvBatchItem {
                    slot: 0,
                    length: 0,
                    kernel_us: None,
                    ecn: Ecn::NotEct,
                    oversize: true,
                });
                RecvBatchStep::Packets(1)
            }
            Received::Empty => RecvBatchStep::Empty,
            Received::Temporary => RecvBatchStep::Temporary,
            Received::Failed => RecvBatchStep::Failed,
        }
    }
}

fn send_raw(socket: &Socket, bytes: &[u8], destination: Option<&SockAddr>) -> io::Result<()> {
    match destination {
        Some(destination) => socket.send_to(bytes, destination),
        None => socket.send(bytes),
    }
    .map(|_| ())
}

/// One receive attempt that never blocks.
pub(crate) enum Received {
    Datagram {
        length: usize,
        source: SocketAddr,
        /// The kernel's receive time on the now_us clock (macOS), None where the platform gives none.
        kernel_us: Option<i64>,
        /// IP ECN codepoint read from ancillary data when available, else `Ecn::NotEct`.
        #[cfg_attr(any(target_os = "linux", target_os = "android"), allow(dead_code))]
        ecn: Ecn,
    },
    /// Nothing queued.
    Empty,
    /// A datagram larger than the buffer (dropped).
    Oversize,
    /// A temporary error (counted, the loop continues).
    Temporary,
    /// Anything else: the attempt fails with socket_error.
    Failed,
}

/// Apple targets read the kernel's receive time with each datagram (§11.2); other platforms only dequeue.
pub(crate) fn receive(socket: &Socket, buffer: &mut [u8]) -> Received {
    #[cfg(target_vendor = "apple")]
    return platform::receive_timestamped(socket, buffer);
    #[cfg(not(target_vendor = "apple"))]
    receive_dequeued(socket, buffer)
}

/// §11.2: a datagram's arrival time is its kernel receive time when that is present, not later than its dequeue
/// time and at most 1 s before it; otherwise the dequeue time.
pub(crate) fn arrival_time(kernel_us: Option<i64>, dequeued_us: i64) -> i64 {
    match kernel_us {
        Some(kernel) if kernel <= dequeued_us && dequeued_us.saturating_sub(kernel) <= SECOND => {
            kernel
        }
        _ => dequeued_us,
    }
}

#[cfg_attr(target_vendor = "apple", allow(dead_code))]
fn receive_dequeued(socket: &Socket, buffer: &mut [u8]) -> Received {
    // SAFETY: MaybeUninit<u8> has the layout of u8 and the buffer is initialized.
    let uninit = unsafe {
        std::slice::from_raw_parts_mut(
            buffer.as_mut_ptr() as *mut std::mem::MaybeUninit<u8>,
            buffer.len(),
        )
    };
    match socket.recv_from_with_flags(uninit, platform::NONBLOCKING_FLAGS) {
        Ok((length, source)) => match source.as_socket() {
            Some(_) if length >= buffer.len() => Received::Oversize,
            Some(source) => Received::Datagram {
                length,
                source,
                kernel_us: None,
                ecn: Ecn::NotEct,
            },
            None => Received::Temporary,
        },
        Err(error) => receive_error(&error),
    }
}

/// A failed receive, by its class.
fn receive_error(error: &io::Error) -> Received {
    match error.raw_os_error().map(platform::receive_class) {
        Some(ReceiveClass::Empty) => Received::Empty,
        Some(ReceiveClass::Oversize) => Received::Oversize,
        Some(ReceiveClass::Temporary) => Received::Temporary,
        _ => Received::Failed,
    }
}

pub(crate) enum ReceiveClass {
    Empty,
    Oversize,
    Temporary,
    Failed,
}

/// §7.3, §9.1: user-interactive QoS on macOS, THREAD_PRIORITY_HIGHEST on Windows.
pub(crate) fn raise_thread_priority() {
    platform::raise_thread_priority();
}

/// Why a wait returned.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Woken {
    pub readable: bool,
    pub woken: bool,
}

pub(crate) use platform::{Waiter, Waker};

#[cfg(target_vendor = "apple")]
mod platform {
    use std::io;
    use std::os::fd::AsRawFd;
    use std::sync::Arc;

    use socket2::Socket;

    use super::{ReceiveClass, Role, Woken};

    /// macOS `<netinet/in.h>`: IP_DONTFRAG 28 (libc has it), IPV6_DONTFRAG 62.
    pub(crate) const IPV6_DONTFRAG: libc::c_int = 62;
    /// macOS `<sys/socket.h>`: SO_NET_SERVICE_TYPE and its classes.
    pub(crate) const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
    pub(crate) const NET_SERVICE_TYPE_VI: libc::c_int = 3;
    pub(crate) const NET_SERVICE_TYPE_VO: libc::c_int = 4;
    pub(super) const NONBLOCKING_FLAGS: libc::c_int = libc::MSG_DONTWAIT;
    /// `send_host_now`'s flags: none. A macOS host's sockets block, and XNU refuses a `MSG_DONTWAIT` send with EAGAIN
    /// whenever another thread holds the socket's send lock (`sblock` does not wait under that flag), which every
    /// video datagram takes: beside a busy desktop's video that refused about one AUDIO in ten. Without the flag the
    /// send waits for that lock and nothing else: plain UDP keeps no bytes in the socket's send buffer, so XNU never
    /// waits for room in it, and a full interface queue is ENOBUFS at once. A content filter or flow divert can hold
    /// bytes there, and then this send waits for room as the video send beside it already does.
    pub(super) const SEND_NOW_FLAGS: libc::c_int = 0;

    fn set_int(socket: &Socket, level: libc::c_int, name: libc::c_int, value: libc::c_int) -> bool {
        // SAFETY: passes one c_int to setsockopt on an open socket.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                name,
                &value as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            ) == 0
        }
    }

    pub(super) fn before_bind(_socket: &Socket) -> io::Result<()> {
        Ok(())
    }

    /// After the listener's exclusive bind: SO_REUSEPORT, so the attempt's connected sockets can bind beside it. A
    /// later bind that does not ask for the option still fails (XNU compares it with the holder's options). When the
    /// option is refused, connecting fails and the listener sends everything.
    pub(super) fn after_bind(socket: &Socket) {
        // Only the macOS host binds beside its listener; other Apple targets are viewer-only.
        if cfg!(target_os = "macos") {
            let _ = socket.set_reuse_port(true);
        }
    }

    pub(super) fn dont_fragment(socket: &Socket, is_ipv4: bool) {
        if is_ipv4 {
            set_int(socket, libc::IPPROTO_IP, libc::IP_DONTFRAG, 1);
        } else {
            set_int(socket, libc::IPPROTO_IPV6, IPV6_DONTFRAG, 1);
        }
    }

    pub(super) fn service_class(socket: &Socket, _is_ipv4: bool, role: Role) {
        let class = match role {
            Role::Host => NET_SERVICE_TYPE_VI,
            Role::HostVoice | Role::Viewer => NET_SERVICE_TYPE_VO,
        };
        set_int(socket, libc::SOL_SOCKET, SO_NET_SERVICE_TYPE, class);
    }

    /// Outgoing ECT(1) marking on macOS (`0x01` / `0x00`, preserving `SO_NET_SERVICE_TYPE` WMM class).
    pub(super) fn set_ect1(socket: &Socket, is_ipv4: bool, enabled: bool) -> bool {
        let tos: libc::c_int = if enabled { 0x01 } else { 0x00 };
        if is_ipv4 {
            set_int(socket, libc::IPPROTO_IP, libc::IP_TOS, tos)
        } else {
            set_int(socket, libc::IPPROTO_IPV6, libc::IPV6_TCLASS, tos)
        }
    }

    /// Kernel receive times in mach_absolute_time units on every received datagram (§11.2), and
    /// incoming ECN/TOS ancillary data on viewer sockets (zero extra syscalls via existing `recvmsg`).
    pub(super) fn after_create(socket: &Socket, is_ipv4: bool, role: Role) {
        set_int(socket, libc::SOL_SOCKET, libc::SO_TIMESTAMP_MONOTONIC, 1);
        if role == Role::Viewer {
            if is_ipv4 {
                set_int(socket, libc::IPPROTO_IP, libc::IP_RECVTOS, 1);
            } else {
                set_int(socket, libc::IPPROTO_IPV6, libc::IPV6_RECVTCLASS, 1);
            }
        }
    }

    pub(super) fn receive_class(code: i32) -> ReceiveClass {
        super::unix_receive_class(code)
    }

    /// `<sys/socket.h>`: the control message carrying SO_TIMESTAMP_MONOTONIC's uint64_t.
    pub(crate) const SCM_TIMESTAMP_MONOTONIC: libc::c_int = 0x04;

    /// One nonblocking recvmsg, with the kernel receive time and ECN codepoint when delivered.
    pub(super) fn receive_timestamped(socket: &Socket, buffer: &mut [u8]) -> super::Received {
        use super::Received;
        let mut io = libc::iovec {
            iov_base: buffer.as_mut_ptr().cast(),
            iov_len: buffer.len(),
        };
        // u64 words keep the control buffer aligned for cmsghdr; holds both timestamp and TOS/TCLASS.
        let mut control = [0u64; 16];
        // SAFETY: recvmsg writes at most *length bytes of socket address into `storage` and sets *length.
        let received = unsafe {
            socket2::SockAddr::try_init(|storage, length| {
                // SAFETY: an all-zero msghdr is a valid starting value.
                let mut message: libc::msghdr = std::mem::zeroed();
                message.msg_name = storage.cast();
                message.msg_namelen = *length;
                message.msg_iov = &mut io;
                message.msg_iovlen = 1;
                message.msg_control = control.as_mut_ptr().cast();
                message.msg_controllen = std::mem::size_of_val(&control) as libc::socklen_t;
                let received = libc::recvmsg(socket.as_raw_fd(), &mut message, NONBLOCKING_FLAGS);
                if received < 0 {
                    return Err(io::Error::last_os_error());
                }
                *length = message.msg_namelen;
                let truncated = message.msg_flags & libc::MSG_TRUNC != 0;
                let (kernel_us, ecn) = cmsg_meta(&message);
                Ok((received as usize, truncated, kernel_us, ecn))
            })
        };
        let ((length, truncated, kernel_us, ecn), source) = match received {
            Ok(received) => received,
            Err(error) => return super::receive_error(&error),
        };
        if length >= buffer.len() || truncated {
            return Received::Oversize;
        }
        match source.as_socket() {
            Some(source) => Received::Datagram {
                length,
                source,
                kernel_us,
                ecn,
            },
            None => Received::Temporary,
        }
    }

    fn cmsg_meta(message: &libc::msghdr) -> (Option<i64>, super::Ecn) {
        let mut kernel_us = None;
        let mut ecn = super::Ecn::NotEct;
        // SAFETY: walks the control messages recvmsg wrote within msg_controllen.
        unsafe {
            let mut header = libc::CMSG_FIRSTHDR(message);
            while !header.is_null() {
                let level = (*header).cmsg_level;
                let kind = (*header).cmsg_type;
                let len = (*header).cmsg_len as usize;
                if level == libc::SOL_SOCKET
                    && kind == SCM_TIMESTAMP_MONOTONIC
                    && len >= libc::CMSG_LEN(8) as usize
                {
                    let ticks = std::ptr::read_unaligned(libc::CMSG_DATA(header) as *const u64);
                    kernel_us = Some(crate::time::mach_ticks_to_us(ticks));
                } else if level == libc::IPPROTO_IP
                    && (kind == libc::IP_RECVTOS || kind == libc::IP_TOS)
                    && len >= libc::CMSG_LEN(1) as usize
                {
                    let tos = std::ptr::read_unaligned(libc::CMSG_DATA(header) as *const u8);
                    ecn = super::Ecn::from_tos(tos);
                } else if level == libc::IPPROTO_IPV6
                    && kind == libc::IPV6_TCLASS
                    && len >= libc::CMSG_LEN(4) as usize
                {
                    let tclass =
                        std::ptr::read_unaligned(libc::CMSG_DATA(header) as *const libc::c_int);
                    ecn = super::Ecn::from_tos(tclass as u8);
                }
                header = libc::CMSG_NXTHDR(message, header);
            }
        }
        (kernel_us, ecn)
    }

    pub(super) fn raise_thread_priority() {
        // SAFETY: sets the calling thread's QoS class.
        unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
        }
    }

    struct Queue(libc::c_int);

    impl Drop for Queue {
        fn drop(&mut self) {
            // SAFETY: closes the kqueue this struct owns.
            unsafe { libc::close(self.0) };
        }
    }

    const WAKE_IDENT: usize = 1;

    fn change(kq: libc::c_int, ident: usize, filter: i16, flags: u16, fflags: u32) -> bool {
        let event = libc::kevent {
            ident,
            filter,
            flags,
            fflags,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: registers one change on an open kqueue.
        unsafe { libc::kevent(kq, &event, 1, std::ptr::null_mut(), 0, std::ptr::null()) == 0 }
    }

    pub(crate) struct Waiter {
        queue: Arc<Queue>,
        sockets: std::sync::Mutex<Vec<libc::c_int>>,
    }

    #[derive(Clone)]
    pub(crate) struct Waker(Arc<Queue>);

    impl Waker {
        pub fn wake(&self) {
            change(
                self.0 .0,
                WAKE_IDENT,
                libc::EVFILT_USER,
                0,
                libc::NOTE_TRIGGER,
            );
        }
    }

    impl Waiter {
        pub fn new() -> io::Result<Self> {
            // SAFETY: creates a kqueue owned by Queue.
            let kq = unsafe { libc::kqueue() };
            if kq < 0 {
                return Err(io::Error::last_os_error());
            }
            let queue = Arc::new(Queue(kq));
            if !change(
                kq,
                WAKE_IDENT,
                libc::EVFILT_USER,
                libc::EV_ADD | libc::EV_CLEAR,
                0,
            ) {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                queue,
                sockets: std::sync::Mutex::new(Vec::new()),
            })
        }

        pub fn waker(&self) -> Waker {
            Waker(self.queue.clone())
        }

        /// kqueue timeouts are in nanoseconds.
        #[cfg(any(test, feature = "sim"))]
        pub fn is_high_resolution(&self) -> bool {
            true
        }

        /// Watches `socket` for readability instead of every socket watched before.
        pub fn watch(&self, socket: Option<&Socket>) {
            let mut current = self.sockets.lock().expect("waiter sockets");
            for old in current.drain(..) {
                change(
                    self.queue.0,
                    old as usize,
                    libc::EVFILT_READ,
                    libc::EV_DELETE,
                    0,
                );
            }
            if let Some(socket) = socket {
                self.add(&mut current, socket);
            }
        }

        /// Watches `socket` too: an attempt's connected socket beside its listener (§5.3), one listener per
        /// offered address, one probe socket per address the viewer may use.
        pub fn watch_also(&self, socket: &Socket) {
            let mut current = self.sockets.lock().expect("waiter sockets");
            self.add(&mut current, socket);
        }

        /// Stops watching `socket`. Call it before closing the socket: its descriptor number may be reused at once.
        pub fn unwatch(&self, socket: &Socket) {
            let fd = socket.as_raw_fd();
            let mut current = self.sockets.lock().expect("waiter sockets");
            if let Some(index) = current.iter().position(|watched| *watched == fd) {
                current.swap_remove(index);
                change(
                    self.queue.0,
                    fd as usize,
                    libc::EVFILT_READ,
                    libc::EV_DELETE,
                    0,
                );
            }
        }

        fn add(&self, current: &mut Vec<libc::c_int>, socket: &Socket) {
            let fd = socket.as_raw_fd();
            if !current.contains(&fd)
                && change(
                    self.queue.0,
                    fd as usize,
                    libc::EVFILT_READ,
                    libc::EV_ADD,
                    0,
                )
            {
                current.push(fd);
            }
        }

        /// Waits until readable, woken, or `timeout_us` passed (None: no deadline).
        pub fn wait(&self, timeout_us: Option<i64>) -> Woken {
            let spec = timeout_us.map(|us| {
                let us = us.max(0);
                libc::timespec {
                    tv_sec: (us / 1_000_000) as libc::time_t,
                    tv_nsec: ((us % 1_000_000) * 1000) as _,
                }
            });
            let spec_ptr = spec
                .as_ref()
                .map_or(std::ptr::null(), |spec| spec as *const libc::timespec);
            let mut events: [libc::kevent; 4] = unsafe { std::mem::zeroed() };
            // SAFETY: waits on an open kqueue for up to four events.
            let count = unsafe {
                libc::kevent(
                    self.queue.0,
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    4,
                    spec_ptr,
                )
            };
            let mut woken = Woken::default();
            for event in events.iter().take(count.max(0) as usize) {
                if event.filter == libc::EVFILT_USER {
                    woken.woken = true;
                } else if event.filter == libc::EVFILT_READ {
                    woken.readable = true;
                }
            }
            woken
        }
    }
}

#[cfg(all(unix, not(target_vendor = "apple")))]
mod platform {
    use std::io;
    use std::os::fd::AsRawFd;
    use std::sync::Arc;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    use socket2::SockAddr;
    use socket2::Socket;

    use super::{ReceiveClass, Role, Woken};

    pub(super) const NONBLOCKING_FLAGS: libc::c_int = libc::MSG_DONTWAIT;
    /// `send_host_now`'s flags: Linux's UDP send takes no lock another sender holds, so `MSG_DONTWAIT` refuses only
    /// for a full buffer.
    pub(super) const SEND_NOW_FLAGS: libc::c_int = libc::MSG_DONTWAIT;

    fn set_int(socket: &Socket, level: libc::c_int, name: libc::c_int, value: libc::c_int) -> bool {
        // SAFETY: passes one c_int to setsockopt on an open socket.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                name,
                &value as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            ) == 0
        }
    }

    pub(super) fn before_bind(_socket: &Socket) -> io::Result<()> {
        Ok(())
    }

    /// Linux hosts keep one unconnected socket that shares nothing (§5.3).
    pub(super) fn after_bind(_socket: &Socket) {}

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn dont_fragment(socket: &Socket, is_ipv4: bool) {
        if is_ipv4 {
            set_int(
                socket,
                libc::IPPROTO_IP,
                libc::IP_MTU_DISCOVER,
                libc::IP_PMTUDISC_DO,
            );
        } else {
            set_int(
                socket,
                libc::IPPROTO_IPV6,
                libc::IPV6_MTU_DISCOVER,
                libc::IPV6_PMTUDISC_DO,
            );
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    pub(super) fn dont_fragment(_socket: &Socket, _is_ipv4: bool) {}

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn service_class(socket: &Socket, is_ipv4: bool, role: Role) {
        // DSCP CS4 (0x80) for video host, DSCP EF (0xb8) for voice/viewer (best-effort).
        let tos: libc::c_int = match role {
            Role::Host => 0x80,
            Role::HostVoice | Role::Viewer => 0xb8,
        };
        if is_ipv4 {
            set_int(socket, libc::IPPROTO_IP, libc::IP_TOS, tos);
        } else {
            set_int(socket, libc::IPPROTO_IPV6, libc::IPV6_TCLASS, tos);
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    pub(super) fn service_class(_socket: &Socket, _is_ipv4: bool, _role: Role) {}

    /// Outgoing ECT(1) on Linux/Android: DSCP CS4 (`0x80`) + ECT(1) (`0x01`) = `0x81`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn set_ect1(socket: &Socket, is_ipv4: bool, enabled: bool) -> bool {
        let tos: libc::c_int = if enabled { 0x81 } else { 0x80 };
        if is_ipv4 {
            set_int(socket, libc::IPPROTO_IP, libc::IP_TOS, tos)
        } else {
            set_int(socket, libc::IPPROTO_IPV6, libc::IPV6_TCLASS, tos)
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    pub(super) fn set_ect1(_socket: &Socket, _is_ipv4: bool, _enabled: bool) -> bool {
        false
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn after_create(socket: &Socket, is_ipv4: bool, role: Role) {
        if role == Role::Viewer {
            if is_ipv4 {
                set_int(socket, libc::IPPROTO_IP, libc::IP_RECVTOS, 1);
            } else {
                set_int(socket, libc::IPPROTO_IPV6, libc::IPV6_RECVTCLASS, 1);
            }
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    pub(super) fn after_create(_socket: &Socket, _is_ipv4: bool, _role: Role) {}

    pub(super) fn receive_class(code: i32) -> ReceiveClass {
        super::unix_receive_class(code)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn raise_thread_priority() {
        // Best-effort negative nice on the calling NPTL thread (ignores EACCES/EPERM if RLIMIT_NICE == 0).
        unsafe {
            libc::setpriority(libc::PRIO_PROCESS, 0, -5);
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn raise_thread_priority() {}

    #[cfg(any(target_os = "linux", target_os = "android"))]
    static SENDMSG_DSCP_UNSUPPORTED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    /// Sends one UDP datagram tagged DSCP EF (`0xb8`) via `sendmsg` (`IP_TOS` / `IPV6_TCLASS`).
    /// Falls back transparently to plain send if the kernel rejects the cmsg.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn send_host_voice(
        socket: &Socket,
        bytes: &[u8],
        destination: Option<&SockAddr>,
        flags: libc::c_int,
    ) -> Result<(), super::SendErrorClass> {
        use std::sync::atomic::Ordering;
        let fallback = || {
            if flags == SEND_NOW_FLAGS {
                super::send_host_now(socket, bytes, destination)
            } else {
                super::send_host(socket, bytes, destination)
            }
        };
        if SENDMSG_DSCP_UNSUPPORTED.load(Ordering::Relaxed) {
            return fallback();
        }
        let is_ipv4 = match destination {
            Some(dest) => dest.is_ipv4(),
            None => socket
                .local_addr()
                .ok()
                .and_then(|addr| addr.as_socket())
                .is_none_or(|addr| addr.is_ipv4()),
        };
        let mut iov = libc::iovec {
            iov_base: bytes.as_ptr() as *mut libc::c_void,
            iov_len: bytes.len(),
        };
        let mut control = [0u64; 4];
        // SAFETY: zeroed msghdr populated with valid iov, optional destination, and aligned cmsg.
        let rc = unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            if let Some(dest) = destination {
                msg.msg_name = dest.as_ptr() as *mut libc::c_void;
                msg.msg_namelen = dest.len();
            }
            msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
            let space = if is_ipv4 {
                libc::CMSG_SPACE(1) as usize
            } else {
                libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) as usize
            };
            debug_assert!(space <= std::mem::size_of_val(&control));
            msg.msg_controllen = space as _;
            let hdr = libc::CMSG_FIRSTHDR(&msg);
            if !hdr.is_null() {
                if is_ipv4 {
                    (*hdr).cmsg_level = libc::IPPROTO_IP;
                    (*hdr).cmsg_type = libc::IP_TOS;
                    (*hdr).cmsg_len = libc::CMSG_LEN(1) as _;
                    std::ptr::write_unaligned(libc::CMSG_DATA(hdr).cast::<u8>(), 0xb8u8);
                } else {
                    (*hdr).cmsg_level = libc::IPPROTO_IPV6;
                    (*hdr).cmsg_type = libc::IPV6_TCLASS;
                    (*hdr).cmsg_len =
                        libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
                    std::ptr::write_unaligned(
                        libc::CMSG_DATA(hdr) as *mut libc::c_int,
                        0xb8 as libc::c_int,
                    );
                }
            }
            libc::sendmsg(socket.as_raw_fd(), &msg, flags)
        };
        if rc >= 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOPROTOOPT)) {
            SENDMSG_DSCP_UNSUPPORTED.store(true, Ordering::Relaxed);
            return fallback();
        }
        Err(super::host_send_class(
            err.raw_os_error(),
            destination.is_none(),
        ))
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn send_host_batch(
        socket: &Socket,
        packets: &[&[u8]],
        destination: Option<&SockAddr>,
    ) -> (usize, Option<super::SendErrorClass>) {
        if packets.is_empty() {
            return (0, None);
        }
        let mut total_sent = 0usize;
        let connected = destination.is_none();
        while total_sent < packets.len() {
            let chunk = &packets[total_sent..packets.len().min(total_sent + super::RECV_BATCH_MAX)];
            let mut iovs = [libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: 0,
            }; super::RECV_BATCH_MAX];
            // SAFETY: zeroed mmsghdr is valid before initializing fields.
            let mut hdrs: [libc::mmsghdr; super::RECV_BATCH_MAX] = unsafe { std::mem::zeroed() };
            for (idx, pkt) in chunk.iter().enumerate() {
                iovs[idx] = libc::iovec {
                    iov_base: pkt.as_ptr() as *mut libc::c_void,
                    iov_len: pkt.len(),
                };
                hdrs[idx].msg_hdr.msg_iov = &mut iovs[idx];
                hdrs[idx].msg_hdr.msg_iovlen = 1;
                if let Some(dest) = destination {
                    hdrs[idx].msg_hdr.msg_name = dest.as_ptr() as *mut libc::c_void;
                    hdrs[idx].msg_hdr.msg_namelen = dest.len();
                }
            }
            // SAFETY: iovs and destination outlive the sendmmsg syscall.
            // Cast pointers/flags via `as _` for glibc (`*mut`, `c_int`), musl (`c_uint`), and Android (`*const`).
            let rc = unsafe {
                libc::sendmmsg(
                    socket.as_raw_fd(),
                    hdrs.as_mut_ptr() as _,
                    chunk.len() as _,
                    0,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                return (
                    total_sent,
                    Some(super::host_send_class(err.raw_os_error(), connected)),
                );
            }
            if rc == 0 {
                return (total_sent, Some(super::SendErrorClass::Overflow));
            }
            total_sent += rc as usize;
        }
        (total_sent, None)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn cmsg_ecn(message: &libc::msghdr) -> super::Ecn {
        // SAFETY: walks the control messages recvmmsg wrote within msg_controllen.
        unsafe {
            let mut header = libc::CMSG_FIRSTHDR(message);
            while !header.is_null() {
                let level = (*header).cmsg_level;
                let kind = (*header).cmsg_type;
                let len = (*header).cmsg_len as usize;
                if level == libc::IPPROTO_IP
                    && (kind == libc::IP_TOS || kind == libc::IP_RECVTOS)
                    && len >= libc::CMSG_LEN(1) as usize
                {
                    let tos = std::ptr::read_unaligned(libc::CMSG_DATA(header) as *const u8);
                    return super::Ecn::from_tos(tos);
                }
                if level == libc::IPPROTO_IPV6
                    && kind == libc::IPV6_TCLASS
                    && len >= libc::CMSG_LEN(4) as usize
                {
                    let tclass =
                        std::ptr::read_unaligned(libc::CMSG_DATA(header) as *const libc::c_int);
                    return super::Ecn::from_tos(tclass as u8);
                }
                header = libc::CMSG_NXTHDR(message, header);
            }
        }
        super::Ecn::NotEct
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn receive_batch(
        socket: &Socket,
        batch: &mut super::RecvBatch,
    ) -> super::RecvBatchStep {
        let count = (batch.bufs.len() / batch.stride).min(super::RECV_BATCH_MAX);
        let mut iovs = [libc::iovec {
            iov_base: std::ptr::null_mut(),
            iov_len: 0,
        }; super::RECV_BATCH_MAX];
        // Per-slot aligned cmsg buffer (32 bytes) for IP_TOS / IPV6_TCLASS; zero extra syscalls.
        let mut cmsgs = [[0u64; 4]; super::RECV_BATCH_MAX];
        // SAFETY: zeroed mmsghdr is valid before recvmmsg populates it (`msg_name = NULL` skips address copy).
        let mut hdrs: [libc::mmsghdr; super::RECV_BATCH_MAX] = unsafe { std::mem::zeroed() };
        let stride = batch.stride;
        for idx in 0..count {
            iovs[idx] = libc::iovec {
                iov_base: batch.bufs[idx * stride..].as_mut_ptr().cast(),
                iov_len: stride,
            };
            hdrs[idx].msg_hdr.msg_iov = &mut iovs[idx];
            hdrs[idx].msg_hdr.msg_iovlen = 1;
            hdrs[idx].msg_hdr.msg_control = cmsgs[idx].as_mut_ptr().cast();
            hdrs[idx].msg_hdr.msg_controllen = std::mem::size_of_val(&cmsgs[idx]) as _;
        }
        // SAFETY: all buffers, cmsgs and iovs remain valid for the duration of recvmmsg.
        // Cast flags/timeout via `as _` for glibc (`c_int`/`*mut`), musl (`c_uint`), and Android (`*const`).
        let rc = unsafe {
            libc::recvmmsg(
                socket.as_raw_fd(),
                hdrs.as_mut_ptr(),
                count as _,
                libc::MSG_DONTWAIT as _,
                std::ptr::null_mut() as _,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            return match super::receive_error(&err) {
                super::Received::Empty => super::RecvBatchStep::Empty,
                super::Received::Temporary => super::RecvBatchStep::Temporary,
                _ => super::RecvBatchStep::Failed,
            };
        }
        let received = rc as usize;
        if received == 0 {
            return super::RecvBatchStep::Empty;
        }
        for (idx, hdr) in hdrs.iter().take(received).enumerate() {
            let len = hdr.msg_len as usize;
            let truncated = hdr.msg_hdr.msg_flags & libc::MSG_TRUNC != 0;
            let ecn = cmsg_ecn(&hdr.msg_hdr);
            if len >= stride || truncated {
                batch.items.push(super::RecvBatchItem {
                    slot: idx,
                    length: 0,
                    kernel_us: None,
                    ecn: super::Ecn::NotEct,
                    oversize: true,
                });
            } else {
                batch.items.push(super::RecvBatchItem {
                    slot: idx,
                    length: len,
                    kernel_us: None,
                    ecn,
                    oversize: false,
                });
            }
        }
        super::RecvBatchStep::Packets(batch.items.len())
    }

    struct EventFd(libc::c_int);

    impl Drop for EventFd {
        fn drop(&mut self) {
            // SAFETY: closes the eventfd this struct owns.
            unsafe { libc::close(self.0) };
        }
    }

    /// The most sockets one waiter watches: six listeners or probe sockets, a connected socket and spares.
    const WATCHED_MAX: usize = 12;

    pub(crate) struct Waiter {
        event: Arc<EventFd>,
        sockets: std::sync::Mutex<Vec<libc::c_int>>,
    }

    #[derive(Clone)]
    pub(crate) struct Waker(Arc<EventFd>);

    impl Waker {
        pub fn wake(&self) {
            let one: u64 = 1;
            // SAFETY: writes eight bytes to an open eventfd.
            unsafe { libc::write(self.0 .0, &one as *const u64 as *const libc::c_void, 8) };
        }
    }

    impl Waiter {
        pub fn new() -> io::Result<Self> {
            // SAFETY: creates an eventfd owned by EventFd.
            let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                event: Arc::new(EventFd(fd)),
                sockets: std::sync::Mutex::new(Vec::new()),
            })
        }

        pub fn waker(&self) -> Waker {
            Waker(self.event.clone())
        }

        /// ppoll timeouts are in nanoseconds.
        #[cfg(any(test, feature = "sim"))]
        pub fn is_high_resolution(&self) -> bool {
            true
        }

        /// Watches `socket` for readability instead of every socket watched before.
        pub fn watch(&self, socket: Option<&Socket>) {
            let mut current = self.sockets.lock().expect("waiter sockets");
            current.clear();
            current.extend(socket.map(|socket| socket.as_raw_fd()));
        }

        /// Watches `socket` too. One beyond WATCHED_MAX is not watched; its owner's loop still reads it at
        /// every timer.
        pub fn watch_also(&self, socket: &Socket) {
            let fd = socket.as_raw_fd();
            let mut current = self.sockets.lock().expect("waiter sockets");
            if !current.contains(&fd) && current.len() < WATCHED_MAX {
                current.push(fd);
            }
        }

        /// Stops watching `socket`. Call it before closing the socket: its descriptor number may be reused at once.
        pub fn unwatch(&self, socket: &Socket) {
            let fd = socket.as_raw_fd();
            self.sockets
                .lock()
                .expect("waiter sockets")
                .retain(|watched| *watched != fd);
        }

        pub fn wait(&self, timeout_us: Option<i64>) -> Woken {
            let mut fds = [libc::pollfd {
                fd: -1,
                events: libc::POLLIN,
                revents: 0,
            }; WATCHED_MAX + 1];
            fds[0].fd = self.event.0;
            // Copied out under the lock, with no allocation: this runs on every wake of a protocol thread.
            let count = {
                let watched = self.sockets.lock().expect("waiter sockets");
                for (slot, fd) in fds[1..].iter_mut().zip(watched.iter()) {
                    slot.fd = *fd;
                }
                1 + watched.len().min(WATCHED_MAX)
            };
            let spec = timeout_us.map(|us| {
                let us = us.max(0);
                libc::timespec {
                    tv_sec: (us / 1_000_000) as libc::time_t,
                    tv_nsec: ((us % 1_000_000) * 1000) as _,
                }
            });
            let spec_ptr = spec
                .as_ref()
                .map_or(std::ptr::null(), |spec| spec as *const libc::timespec);
            // SAFETY: polls `count` valid descriptors.
            unsafe {
                libc::ppoll(
                    fds.as_mut_ptr(),
                    count as libc::nfds_t,
                    spec_ptr,
                    std::ptr::null(),
                )
            };
            let mut woken = Woken::default();
            if fds[0].revents & libc::POLLIN != 0 {
                let mut value = 0u64;
                // SAFETY: drains the eventfd counter.
                unsafe { libc::read(self.event.0, &mut value as *mut u64 as *mut libc::c_void, 8) };
                woken.woken = true;
            }
            woken.readable = fds[1..count].iter().any(|fd| fd.revents != 0);
            woken
        }
    }
}

/// A connected socket reports a pending ICMP error to its next receive too (§5.16): ECONNREFUSED, ENOPROTOOPT and the
/// unreachables are temporary, EMSGSIZE counts as oversize, and none of them fails the attempt.
#[cfg(unix)]
fn unix_receive_class(code: i32) -> ReceiveClass {
    match code {
        libc::EAGAIN => ReceiveClass::Empty,
        libc::EMSGSIZE => ReceiveClass::Oversize,
        libc::EINTR
        | libc::ECONNREFUSED
        | libc::ENOPROTOOPT
        | libc::ENOBUFS
        | libc::EHOSTUNREACH
        | libc::ENETUNREACH
        | libc::EHOSTDOWN
        | libc::ENETDOWN
        | libc::ENOMEM => ReceiveClass::Temporary,
        _ => ReceiveClass::Failed,
    }
}

#[cfg(windows)]
mod platform {
    use std::io;
    use std::os::windows::io::AsRawSocket;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};

    use socket2::Socket;
    use windows_sys::core::GUID;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED, WAIT_OBJECT_0};
    use windows_sys::Win32::Networking::WinSock::{
        setsockopt, WSACloseEvent, WSACreateEvent, WSAEventSelect, WSAGetLastError, WSAIoctl,
        WSAResetEvent, WSASendMsg, CMSGHDR, FD_READ, IPPROTO_IP, IPPROTO_IPV6, IPV6_TCLASS,
        IP_RECVTOS, IP_TOS, LPFN_WSARECVMSG, MSG_TRUNC, SIO_GET_EXTENSION_FUNCTION_POINTER, SOCKET,
        SOL_SOCKET, WSABUF, WSAEINVAL, WSAENOPROTOOPT, WSAEVENT, WSAMSG,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateWaitableTimerExW, GetCurrentThread, SetEvent, SetThreadPriority,
        SetWaitableTimer, WaitForMultipleObjects, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE,
        THREAD_PRIORITY_HIGHEST, TIMER_ALL_ACCESS,
    };

    use super::{Ecn, ReceiveClass, Received, Role, Woken};

    pub(crate) use windows_sys::Win32::Networking::WinSock::{
        IPV6_DONTFRAG, IP_DONTFRAGMENT, SIO_UDP_CONNRESET, SO_EXCLUSIVEADDRUSE,
    };
    /// Windows `<ws2ipdef.h>`: `IP_ECN` / `IP_RECVECN` (50), `IPV6_ECN` / `IPV6_RECVECN` (50),
    /// and `IPV6_RECVTCLASS` (40).
    const IP_ECN: i32 = 50;
    const IPV6_ECN: i32 = 50;
    const IPV6_RECVTCLASS: i32 = 40;
    /// `<mswsock.h>` `WSAID_WSARECVMSG` GUID (`{f689d7c8-6f1f-436b-8a53-e54fe351c322}`).
    const WSAID_WSARECVMSG: GUID = GUID {
        data1: 0xf689_d7c8,
        data2: 0x6f1f,
        data3: 0x436b,
        data4: [0x8a, 0x53, 0xe5, 0x4f, 0xe3, 0x51, 0xc3, 0x22],
    };
    pub(super) const NONBLOCKING_FLAGS: i32 = 0;
    /// `send_host_now`'s flags: the host's socket is nonblocking already.
    pub(super) const SEND_NOW_FLAGS: i32 = 0;

    static WSARECVMSG: OnceLock<LPFN_WSARECVMSG> = OnceLock::new();
    /// Latched when the running Windows kernel rejects per-packet `WSASendMsg(IP_ECN / IPV6_ECN)`.
    static WSASENDMSG_ECN_UNSUPPORTED: AtomicBool = AtomicBool::new(false);
    /// Latched when the running Windows kernel rejects per-packet `WSASendMsg(IP_TOS / IPV6_TCLASS)`.
    static WSASENDMSG_DSCP_UNSUPPORTED: AtomicBool = AtomicBool::new(false);

    /// Sends one UDP datagram with a single `i32` IP/IPv6 control message via `WSASendMsg`.
    /// Latches `unsupported` and falls back transparently to plain `send_host` on `WSAENOPROTOOPT`/`WSAEINVAL`.
    fn send_host_cmsg(
        socket: &Socket,
        bytes: &[u8],
        destination: Option<&socket2::SockAddr>,
        v4_type: i32,
        v6_type: i32,
        value: i32,
        unsupported: &AtomicBool,
    ) -> Result<(), super::SendErrorClass> {
        if unsupported.load(Ordering::Relaxed) {
            return super::send_host(socket, bytes, destination);
        }
        let is_ipv4 = match destination {
            Some(dest) => dest.is_ipv4(),
            None => socket
                .local_addr()
                .ok()
                .and_then(|addr| addr.as_socket())
                .is_none_or(|addr| addr.is_ipv4()),
        };
        let mut data_buf = WSABUF {
            len: bytes.len() as u32,
            buf: bytes.as_ptr() as *mut u8,
        };
        let hdr_size = std::mem::size_of::<CMSGHDR>();
        let hdr_align = std::mem::align_of::<CMSGHDR>();
        let data_align = std::mem::align_of::<usize>();
        let data_offset = (hdr_size + data_align - 1) & !(data_align - 1);
        let cmsg_len = data_offset + std::mem::size_of::<i32>();
        let cmsg_space = (cmsg_len + hdr_align - 1) & !(hdr_align - 1);
        let mut control = [0u64; 4];
        debug_assert!(cmsg_space <= std::mem::size_of_val(&control));
        let hdr = CMSGHDR {
            cmsg_len,
            cmsg_level: if is_ipv4 { IPPROTO_IP } else { IPPROTO_IPV6 },
            cmsg_type: if is_ipv4 { v4_type } else { v6_type },
        };
        // SAFETY: `control` is 8-byte aligned and large enough for `CMSGHDR` + `i32` payload.
        unsafe {
            let base = control.as_mut_ptr() as *mut u8;
            std::ptr::write_unaligned(base as *mut CMSGHDR, hdr);
            std::ptr::write_unaligned(base.add(data_offset) as *mut i32, value);
        }
        let (name, namelen) = match destination {
            Some(dest) => (dest.as_ptr() as *mut _, dest.len()),
            None => (std::ptr::null_mut(), 0),
        };
        let msg = WSAMSG {
            name,
            namelen,
            lpBuffers: &mut data_buf,
            dwBufferCount: 1,
            Control: WSABUF {
                len: cmsg_space as u32,
                buf: control.as_mut_ptr() as *mut u8,
            },
            dwFlags: 0,
        };
        let mut sent_bytes = 0u32;
        // SAFETY: all pointers inside `msg` remain valid for the synchronous `WSASendMsg` call.
        let status = unsafe {
            WSASendMsg(
                raw(socket),
                &msg,
                0,
                &mut sent_bytes,
                std::ptr::null_mut(),
                None,
            )
        };
        if status == 0 {
            return Ok(());
        }
        // SAFETY: called immediately after failed Winsock call on this thread.
        let code = unsafe { WSAGetLastError() };
        if code == WSAENOPROTOOPT || code == WSAEINVAL {
            unsupported.store(true, Ordering::Relaxed);
            return super::send_host(socket, bytes, destination);
        }
        Err(super::host_send_class(Some(code), destination.is_none()))
    }

    /// Sends one UDP datagram marked with ECT(1) via `WSASendMsg` + `IP_ECN`/`IPV6_ECN = 1`.
    pub(super) fn send_host_ect1(
        socket: &Socket,
        bytes: &[u8],
        destination: Option<&socket2::SockAddr>,
    ) -> Result<(), super::SendErrorClass> {
        send_host_cmsg(
            socket,
            bytes,
            destination,
            IP_ECN,
            IPV6_ECN,
            1,
            &WSASENDMSG_ECN_UNSUPPORTED,
        )
    }

    /// Sends one UDP voice/control datagram marked DSCP EF (`0xb8`) via `WSASendMsg` + `IP_TOS`/`IPV6_TCLASS`.
    pub(super) fn send_host_voice(
        socket: &Socket,
        bytes: &[u8],
        destination: Option<&socket2::SockAddr>,
        _flags: i32,
    ) -> Result<(), super::SendErrorClass> {
        send_host_cmsg(
            socket,
            bytes,
            destination,
            IP_TOS,
            IPV6_TCLASS,
            0xb8,
            &WSASENDMSG_DSCP_UNSUPPORTED,
        )
    }

    fn resolve_wsarecvmsg(socket: &Socket) -> LPFN_WSARECVMSG {
        *WSARECVMSG.get_or_init(|| {
            let mut func: LPFN_WSARECVMSG = None;
            let mut returned = 0u32;
            let guid = WSAID_WSARECVMSG;
            // SAFETY: synchronous WSAIoctl querying the Winsock WSARecvMsg extension pointer.
            let status = unsafe {
                WSAIoctl(
                    raw(socket),
                    SIO_GET_EXTENSION_FUNCTION_POINTER,
                    &guid as *const GUID as *const core::ffi::c_void,
                    std::mem::size_of::<GUID>() as u32,
                    &mut func as *mut LPFN_WSARECVMSG as *mut core::ffi::c_void,
                    std::mem::size_of::<LPFN_WSARECVMSG>() as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                    None,
                )
            };
            if status == 0 {
                func
            } else {
                None
            }
        })
    }

    fn parse_win_cmsg_ecn(control: &[u8]) -> Ecn {
        let hdr_size = std::mem::size_of::<CMSGHDR>();
        let hdr_align = std::mem::align_of::<CMSGHDR>();
        let data_align = std::mem::align_of::<usize>();
        let data_offset = (hdr_size + data_align - 1) & !(data_align - 1);
        let mut offset = 0usize;
        while offset + hdr_size <= control.len() {
            // SAFETY: bounds checked above; read_unaligned handles any alignment.
            let hdr =
                unsafe { std::ptr::read_unaligned(control.as_ptr().add(offset) as *const CMSGHDR) };
            let cmsg_len = hdr.cmsg_len;
            if cmsg_len < data_offset || offset + cmsg_len > control.len() {
                break;
            }
            let payload = &control[offset + data_offset..offset + cmsg_len];
            let level = hdr.cmsg_level;
            let kind = hdr.cmsg_type;
            let is_v4_ecn =
                level == IPPROTO_IP && (kind == IP_ECN || kind == IP_TOS || kind == IP_RECVTOS);
            let is_v6_ecn = level == IPPROTO_IPV6
                && (kind == IPV6_ECN || kind == IPV6_TCLASS || kind == IPV6_RECVTCLASS);
            if is_v4_ecn || is_v6_ecn {
                if payload.len() >= 4 {
                    let val = i32::from_ne_bytes([payload[0], payload[1], payload[2], payload[3]]);
                    return Ecn::from_tos(val as u8);
                } else if !payload.is_empty() {
                    return Ecn::from_tos(payload[0]);
                }
            }
            let step = (cmsg_len + hdr_align - 1) & !(hdr_align - 1);
            if step == 0 {
                break;
            }
            offset = offset.saturating_add(step);
        }
        Ecn::NotEct
    }

    /// Reads one datagram with ancillary ECN markings via `WSARecvMsg`, falling back cleanly to
    /// `receive_dequeued` when `WSARecvMsg` is unavailable.
    pub(super) fn receive_with_ecn(socket: &Socket, buffer: &mut [u8]) -> Received {
        let Some(wsarecvmsg) = resolve_wsarecvmsg(socket) else {
            return super::receive_dequeued(socket, buffer);
        };
        let mut data_buf = WSABUF {
            len: buffer.len() as u32,
            buf: buffer.as_mut_ptr(),
        };
        let mut control = [0u64; 16];
        let mut received_bytes = 0u32;
        let mut truncated = false;
        let mut ecn = Ecn::NotEct;
        // SAFETY: WSARecvMsg writes into `storage`, `buffer`, and `control` within their lengths.
        let result = unsafe {
            socket2::SockAddr::try_init(|storage, length| {
                let mut msg = WSAMSG {
                    name: storage.cast(),
                    namelen: *length,
                    lpBuffers: &mut data_buf,
                    dwBufferCount: 1,
                    Control: WSABUF {
                        len: std::mem::size_of_val(&control) as u32,
                        buf: control.as_mut_ptr().cast(),
                    },
                    dwFlags: 0,
                };
                let status = wsarecvmsg(
                    raw(socket),
                    &mut msg,
                    &mut received_bytes,
                    std::ptr::null_mut(),
                    None,
                );
                if status != 0 {
                    return Err(io::Error::from_raw_os_error(WSAGetLastError()));
                }
                *length = msg.namelen.max(0) as _;
                truncated = (msg.dwFlags & MSG_TRUNC) != 0;
                let ctrl_len = (msg.Control.len as usize).min(std::mem::size_of_val(&control));
                // SAFETY: `control` is initialized and `ctrl_len` is bounded by its byte size.
                let ctrl_slice =
                    std::slice::from_raw_parts(control.as_ptr() as *const u8, ctrl_len);
                ecn = parse_win_cmsg_ecn(ctrl_slice);
                Ok(())
            })
        };
        match result {
            Ok(((), source)) => {
                let length = received_bytes as usize;
                if length >= buffer.len() || truncated {
                    return Received::Oversize;
                }
                let addr = source
                    .as_socket()
                    .or_else(|| socket.peer_addr().ok().and_then(|peer| peer.as_socket()));
                match addr {
                    Some(source) => Received::Datagram {
                        length,
                        source,
                        kernel_us: None,
                        ecn,
                    },
                    None => Received::Temporary,
                }
            }
            Err(error) => super::receive_error(&error),
        }
    }

    fn raw(socket: &Socket) -> SOCKET {
        socket.as_raw_socket() as SOCKET
    }

    fn set_int(socket: &Socket, level: i32, name: i32, value: i32) -> bool {
        // SAFETY: passes one i32 to setsockopt on an open socket.
        unsafe {
            setsockopt(
                raw(socket),
                level,
                name,
                &value as *const i32 as *const u8,
                4,
            ) == 0
        }
    }

    /// SO_EXCLUSIVEADDRUSE before bind, so no other socket can share the port (§3.9).
    pub(super) fn before_bind(socket: &Socket) -> io::Result<()> {
        if set_int(socket, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, 1) {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Windows hosts keep one unconnected socket that shares nothing (§5.3).
    pub(super) fn after_bind(_socket: &Socket) {}

    pub(super) fn dont_fragment(socket: &Socket, is_ipv4: bool) {
        if is_ipv4 {
            set_int(socket, IPPROTO_IP, IP_DONTFRAGMENT, 1);
        } else {
            set_int(socket, IPPROTO_IPV6, IPV6_DONTFRAG, 1);
        }
    }

    pub(super) fn service_class(socket: &Socket, is_ipv4: bool, role: Role) {
        // Best-effort DSCP CS4 (0x80) for video host, DSCP EF (0xb8) for voice/viewer.
        let tos: i32 = match role {
            Role::Host => 0x80,
            Role::HostVoice | Role::Viewer => 0xb8,
        };
        if is_ipv4 {
            set_int(socket, IPPROTO_IP, IP_TOS, tos);
        } else {
            set_int(socket, IPPROTO_IPV6, IPV6_TCLASS, tos);
        }
    }

    /// Outgoing ECT(1) on Windows is applied per-packet via `WSASendMsg` (`IP_ECN` / `IPV6_ECN`)
    /// rather than `setsockopt(IP_ECN)`, which on Windows only toggles receive-side ECN cmsgs.
    pub(super) fn set_ect1(_socket: &Socket, _is_ipv4: bool, _enabled: bool) -> bool {
        !WSASENDMSG_ECN_UNSUPPORTED.load(Ordering::Relaxed)
    }

    /// Disables SIO_UDP_CONNRESET so an ICMP port unreachable does not fail later receives (§5.3),
    /// and enables best-effort incoming ECN ancillary data on viewer sockets.
    pub(super) fn after_create(socket: &Socket, is_ipv4: bool, role: Role) {
        let disable: u32 = 0;
        let mut returned = 0u32;
        // SAFETY: a synchronous WSAIoctl with a four-byte input and no output.
        unsafe {
            WSAIoctl(
                raw(socket),
                SIO_UDP_CONNRESET,
                &disable as *const u32 as *const core::ffi::c_void,
                4,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
                None,
            );
        }
        if role == Role::Viewer {
            if is_ipv4 {
                if !set_int(socket, IPPROTO_IP, IP_ECN, 1) {
                    set_int(socket, IPPROTO_IP, IP_RECVTOS, 1);
                }
            } else if !set_int(socket, IPPROTO_IPV6, IPV6_ECN, 1) {
                set_int(socket, IPPROTO_IPV6, IPV6_RECVTCLASS, 1);
            }
        }
    }

    pub(super) fn receive_class(code: i32) -> ReceiveClass {
        use windows_sys::Win32::Networking::WinSock::*;
        match code {
            WSAEWOULDBLOCK => ReceiveClass::Empty,
            WSAEMSGSIZE => ReceiveClass::Oversize,
            WSAEINTR | WSAECONNRESET | WSAENOBUFS | WSAEHOSTUNREACH | WSAENETUNREACH
            | WSAENETDOWN | WSAENETRESET => ReceiveClass::Temporary,
            _ => ReceiveClass::Failed,
        }
    }

    pub(super) fn raise_thread_priority() {
        // SAFETY: raises the calling thread's priority.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
    }

    struct Handles {
        wake: HANDLE,
        timer: HANDLE,
        socket_event: WSAEVENT,
    }

    // SAFETY: kernel object handles may be used from any thread.
    unsafe impl Send for Handles {}
    // SAFETY: as above; SetEvent and WaitForMultipleObjects are thread-safe.
    unsafe impl Sync for Handles {}

    impl Drop for Handles {
        fn drop(&mut self) {
            // SAFETY: closes the handles this struct created.
            unsafe {
                CloseHandle(self.wake);
                CloseHandle(self.timer);
                WSACloseEvent(self.socket_event);
            }
        }
    }

    pub(crate) struct Waiter {
        handles: Arc<Handles>,
        /// The sockets whose FD_READ sets the one socket event.
        watched: std::sync::Mutex<Vec<SOCKET>>,
        #[cfg(any(test, feature = "sim"))]
        high_resolution: bool,
    }

    #[derive(Clone)]
    pub(crate) struct Waker(Arc<Handles>);

    impl Waker {
        pub fn wake(&self) {
            // SAFETY: signals an event this waker keeps alive.
            unsafe { SetEvent(self.0.wake) };
        }
    }

    impl Waiter {
        pub fn new() -> io::Result<Self> {
            // SAFETY: creates an auto-reset event, a high-resolution timer and a WSA event.
            let (wake, mut timer, socket_event) = unsafe {
                (
                    CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()),
                    CreateWaitableTimerExW(
                        std::ptr::null(),
                        std::ptr::null(),
                        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                        TIMER_ALL_ACCESS,
                    ),
                    WSACreateEvent(),
                )
            };
            #[cfg(any(test, feature = "sim"))]
            let high_resolution = !timer.is_null();
            if timer.is_null() {
                // SAFETY: older Windows without high-resolution timers: a normal timer.
                timer = unsafe {
                    CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), 0, TIMER_ALL_ACCESS)
                };
            }
            if wake.is_null() || timer.is_null() || socket_event == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                handles: Arc::new(Handles {
                    wake,
                    timer,
                    socket_event,
                }),
                watched: std::sync::Mutex::new(Vec::new()),
                #[cfg(any(test, feature = "sim"))]
                high_resolution,
            })
        }

        pub fn waker(&self) -> Waker {
            Waker(self.handles.clone())
        }

        /// The timer is a CREATE_WAITABLE_TIMER_HIGH_RESOLUTION one, not the fallback for older Windows.
        #[cfg(any(test, feature = "sim"))]
        pub fn is_high_resolution(&self) -> bool {
            self.high_resolution
        }

        /// Watches `socket` for readability instead of every socket watched before. WSAEventSelect also makes
        /// the socket nonblocking.
        pub fn watch(&self, socket: Option<&Socket>) {
            self.watched.lock().expect("waiter sockets").clear();
            if let Some(socket) = socket {
                self.watch_also(socket);
            }
        }

        /// Watches `socket` too: several sockets set the one event, and the waiter's owner reads every one of
        /// them after a wake.
        pub fn watch_also(&self, socket: &Socket) {
            let raw = raw(socket);
            let mut watched = self.watched.lock().expect("waiter sockets");
            if watched.contains(&raw) {
                return;
            }
            // SAFETY: associates the event with an open socket.
            let status = unsafe { WSAEventSelect(raw, self.handles.socket_event, FD_READ as i32) };
            if status == 0 {
                watched.push(raw);
            }
        }

        /// Stops watching `socket`. Call it before closing the socket: its handle may be reused at once.
        pub fn unwatch(&self, socket: &Socket) {
            let raw = raw(socket);
            let mut watched = self.watched.lock().expect("waiter sockets");
            if let Some(index) = watched.iter().position(|other| *other == raw) {
                watched.swap_remove(index);
                // SAFETY: clears the event association of an open socket.
                unsafe { WSAEventSelect(raw, 0, 0) };
            }
        }

        pub fn wait(&self, timeout_us: Option<i64>) -> Woken {
            let watching = !self.watched.lock().expect("waiter sockets").is_empty();
            let mut handles = [
                self.handles.wake,
                self.handles.socket_event as HANDLE,
                self.handles.timer,
            ];
            let mut count = if watching { 2 } else { 1 };
            if !watching {
                handles[1] = self.handles.timer;
            }
            if let Some(us) = timeout_us {
                let due = -(us.max(0) * 10).max(1);
                // SAFETY: arms the waitable timer with a relative due time in 100 ns units.
                unsafe { SetWaitableTimer(self.handles.timer, &due, 0, None, std::ptr::null(), 0) };
                count += 1;
            }
            // SAFETY: waits on `count` open handles.
            let status =
                unsafe { WaitForMultipleObjects(count as u32, handles.as_ptr(), 0, INFINITE) };
            let mut woken = Woken::default();
            if status == WAIT_FAILED {
                return woken;
            }
            let index = status.wrapping_sub(WAIT_OBJECT_0) as usize;
            if index == 0 {
                woken.woken = true;
            } else if index == 1 && watching {
                // SAFETY: resets the manual-reset WSA event before the caller drains the socket.
                unsafe { WSAResetEvent(self.handles.socket_event) };
                woken.readable = true;
            }
            woken
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    /// The socket of an address a router stands before is bound to an interface before it connects, so that
    /// what it sends leaves through that interface or not at all, whatever the routes say. Shown on the one
    /// interface every computer has: bound to loopback, a socket reaches a loopback listener, and has no way to
    /// an address of another network that the system does have a way to.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_socket_bound_to_an_interface_sends_through_it_or_not_at_all() {
        // SAFETY: the name is a NUL-terminated string.
        let loopback = unsafe { libc::if_nametoindex(c"lo0".as_ptr()) };
        assert_ne!(loopback, 0, "the loopback interface");
        let own: IpAddr = Ipv4Addr::LOCALHOST.into();
        let listener = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let listening = listener.local_addr().unwrap();
        listener
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let bound = connect_viewer_from(listening, own, Some(loopback)).expect("through loopback");
        bound.send(&[7]).unwrap();
        assert_eq!(listener.recv(&mut [0u8; 8]).unwrap(), 1);

        assert!(
            connect_viewer_from(listening, own, Some(0)).is_err(),
            "no interface has index 0"
        );
        // Where this computer has a network at all: the same call that connects unbound finds no way bound.
        let elsewhere = SocketAddr::from((Ipv4Addr::new(192, 0, 2, 1), 49379));
        let unbound = connect_viewer(elsewhere).and_then(|socket| socket.local_addr());
        if let Some(local) = unbound.ok().and_then(|local| local.as_socket()) {
            assert!(connect_viewer_from(elsewhere, local.ip(), None).is_ok());
            assert!(connect_viewer_from(elsewhere, local.ip(), Some(loopback)).is_err());
        }
    }

    #[test]
    fn retry_rules_follow_section_5_16() {
        let waits = std::cell::Cell::new(0);
        let mut calls = 0;
        let report = send_with_retry(
            || {
                calls += 1;
                if calls == 1 {
                    Err(SendErrorClass::Overflow)
                } else {
                    Ok(())
                }
            },
            |us| {
                assert_eq!(us, 500);
                waits.set(waits.get() + 1)
            },
        );
        assert_eq!(
            report,
            SendReport {
                errors: [Some(SendErrorClass::Overflow), None],
                delivered: true
            }
        );
        assert_eq!(waits.get(), 1);
        let dropped = send_with_retry(|| Err(SendErrorClass::Unreachable), |_| {});
        assert!(!dropped.delivered);
        assert_eq!(dropped.final_error(), Some(SendErrorClass::Unreachable));
        let fatal = send_with_retry(|| Err(SendErrorClass::TooLarge), |_| panic!("no retry"));
        assert_eq!(fatal.errors, [Some(SendErrorClass::TooLarge), None]);
    }

    #[cfg(unix)]
    #[test]
    fn unix_error_classes() {
        assert_eq!(classify(libc::ENOBUFS), SendErrorClass::Overflow);
        assert_eq!(classify(libc::EAGAIN), SendErrorClass::Overflow);
        assert_eq!(classify(libc::EHOSTUNREACH), SendErrorClass::Unreachable);
        assert_eq!(classify(libc::ENETDOWN), SendErrorClass::Unreachable);
        assert_eq!(classify(libc::ECONNREFUSED), SendErrorClass::Temporary);
        assert_eq!(classify(libc::EADDRNOTAVAIL), SendErrorClass::AddressGone);
        assert_eq!(classify(libc::EMSGSIZE), SendErrorClass::TooLarge);
        assert_eq!(classify(libc::EBADF), SendErrorClass::Other);
    }

    #[cfg(windows)]
    #[test]
    fn windows_error_classes_and_constants() {
        use windows_sys::Win32::Networking::WinSock::*;
        assert_eq!(classify(WSAENOBUFS), SendErrorClass::Overflow);
        assert_eq!(classify(WSAEWOULDBLOCK), SendErrorClass::Overflow);
        assert_eq!(classify(WSAENETUNREACH), SendErrorClass::Unreachable);
        assert_eq!(classify(WSAECONNRESET), SendErrorClass::Temporary);
        assert_eq!(classify(WSAEADDRNOTAVAIL), SendErrorClass::AddressGone);
        assert_eq!(classify(WSAEMSGSIZE), SendErrorClass::TooLarge);
        assert_eq!(platform::IP_DONTFRAGMENT, 14);
        assert_eq!(platform::IPV6_DONTFRAG, 14);
        assert_eq!(platform::SIO_UDP_CONNRESET, 0x9800_000C);
        assert_eq!(platform::SO_EXCLUSIVEADDRUSE, !4);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_constants_match_the_sdk_headers() {
        assert_eq!(libc::IP_DONTFRAG, 28);
        assert_eq!(platform::IPV6_DONTFRAG, 62);
        assert_eq!(platform::SO_NET_SERVICE_TYPE, 0x1116);
        assert_eq!(platform::NET_SERVICE_TYPE_VI, 3);
        assert_eq!(platform::NET_SERVICE_TYPE_VO, 4);
        assert_eq!(libc::SO_TIMESTAMP_MONOTONIC, 0x0800);
        assert_eq!(platform::SCM_TIMESTAMP_MONOTONIC, 0x04);
    }

    /// §11.2: the kernel receive time is used only when it is plausible.
    #[test]
    fn arrival_falls_back_to_the_dequeue_time() {
        assert_eq!(arrival_time(None, 5_000_000), 5_000_000);
        assert_eq!(arrival_time(Some(4_990_000), 5_000_000), 4_990_000);
        assert_eq!(arrival_time(Some(5_000_000), 5_000_000), 5_000_000);
        assert_eq!(
            arrival_time(Some(5_000_001), 5_000_000),
            5_000_000,
            "later than now"
        );
        assert_eq!(arrival_time(Some(4_000_000), 5_000_000), 4_000_000);
        assert_eq!(
            arrival_time(Some(3_999_999), 5_000_000),
            5_000_000,
            "over 1 s old"
        );
    }

    /// §11.2 on macOS: both endpoints' sockets report a kernel receive time on the now_us clock that lies between
    /// the datagram's send time and the moment it is seen queued, at least 5 ms before its dequeue, so it is not
    /// the dequeue time itself.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_kernel_receive_times_lie_between_send_and_dequeue() {
        let host = bind_host(loopback(), 0, false).unwrap();
        let address = host.local_addr().unwrap().as_socket().unwrap();
        let viewer = connect_viewer(address).unwrap();
        let viewer_address = viewer.local_addr().unwrap().as_socket().unwrap();
        let mut buffer = [0u8; 64];
        for (from, to, destination) in [
            (&viewer, &host, None),
            (&host, &viewer, Some(viewer_address)),
        ] {
            let sent = crate::now_us();
            let destination = destination.map(SockAddr::from);
            send_host(from, b"stamp", destination.as_ref()).unwrap();
            // Loopback can queue the datagram, and stamp it, well after send returns on a loaded machine, so the
            // 5 ms that separate its receive time from the dequeue are counted from when it is seen queued.
            assert!(turns_readable(to), "the datagram arrives");
            let queued = crate::now_us();
            std::thread::sleep(std::time::Duration::from_millis(5));
            let Received::Datagram {
                length, kernel_us, ..
            } = receive(to, &mut buffer)
            else {
                panic!("expected a datagram");
            };
            let dequeued = crate::now_us();
            assert_eq!(&buffer[..length], b"stamp");
            let kernel = kernel_us.expect("SO_TIMESTAMP_MONOTONIC delivers a time");
            assert!(kernel >= sent - 1, "kernel {kernel} before send {sent}");
            assert!(
                kernel <= queued,
                "kernel {kernel} after the datagram was seen queued at {queued}"
            );
            assert!(
                dequeued - kernel >= 4_000,
                "{} us: not the dequeue time",
                dequeued - kernel
            );
            assert_eq!(arrival_time(kernel_us, dequeued), kernel);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_constants() {
        assert_eq!(libc::IP_MTU_DISCOVER, 10);
        assert_eq!(libc::IP_PMTUDISC_DO, 2);
        assert_eq!(libc::IPV6_MTU_DISCOVER, 23);
        assert_eq!(libc::IPV6_PMTUDISC_DO, 2);
    }

    fn loopback() -> IpAddr {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }

    /// §3.9: a second bind to the same address and port fails. Elsewhere than macOS that holds even when it asks for
    /// address reuse; a macOS listener shares its port with sockets that ask for SO_REUSEPORT, so that its
    /// connected sockets can bind beside it (§5.3, §14).
    #[test]
    fn host_bind_is_exclusive() {
        let first = bind_host(loopback(), 0, false).unwrap();
        let port = first.local_addr().unwrap().as_socket().unwrap().port();
        let second = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        let _ = second.set_reuse_address(true);
        #[cfg(all(unix, not(target_os = "solaris")))]
        let _ = second.set_reuse_port(true);
        let target = SockAddr::from(SocketAddr::new(loopback(), port));
        assert_eq!(
            second.bind(&target).is_ok(),
            cfg!(target_os = "macos"),
            "only a macOS listener shares its port, and only with SO_REUSEPORT"
        );
        drop(second);
        let err = bind_host(loopback(), port, false).map(|_| ()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        let fallback = bind_host(loopback(), port, true).unwrap();
        assert_ne!(
            fallback.local_addr().unwrap().as_socket().unwrap().port(),
            port,
            "ephemeral fallback"
        );
        drop(first);
        assert!(
            bind_host(loopback(), port, false).is_ok(),
            "closing releases the port"
        );
    }

    /// What XNU sets on a connected UDP socket from an ICMP error that quotes its 4-tuple: the union of
    /// `inetctlerrmap` (bsd/netinet/ip_input.c) and `inet6ctlerrmap` (bsd/netinet6/ip6_input.c). Port unreachable,
    /// parameter problem, host or net unreachable, time exceeded, fragmentation needed or packet too big.
    #[cfg(unix)]
    const ICMP_ERRNOS: [i32; 6] = [
        libc::ECONNREFUSED,
        libc::ENOPROTOOPT,
        libc::EHOSTUNREACH,
        libc::ENETUNREACH,
        libc::EHOSTDOWN,
        libc::EMSGSIZE,
    ];

    /// §5.16: a pending ICMP error surfaces on whichever call comes next, so a receive may report one (a port
    /// unreachable mid-rebind, or one anyone on the path forged); none of them may fail the attempt.
    #[cfg(unix)]
    #[test]
    fn icmp_errors_on_receive_never_fail_the_attempt() {
        for code in ICMP_ERRNOS {
            assert!(
                !matches!(unix_receive_class(code), ReceiveClass::Failed),
                "errno {code}"
            );
        }
    }

    /// §5.16 round 6: on the macOS host's connected socket an ICMP-raised errno is retried at once, without the
    /// 0.5 ms wait, and a successful retry sends the datagram. When the immediate retry fails too, EMSGSIZE is the
    /// local MTU (path_mtu) and every other errno drops the datagram. The listener never sees these errors and keeps
    /// the table's classes.
    #[cfg(unix)]
    #[test]
    fn icmp_errors_on_a_connected_host_send_are_retried_at_once() {
        let connected_send = |tries: [Option<i32>; 2]| {
            let mut tries = tries.into_iter();
            send_with_retry(
                || {
                    tries
                        .next()
                        .flatten()
                        .map_or(Ok(()), |code| Err(host_send_class(Some(code), true)))
                },
                |_| panic!("no 0.5 ms wait"),
            )
        };
        for code in ICMP_ERRNOS {
            assert!(connected_send([Some(code), None]).delivered, "errno {code}");
            let expected = if code == libc::EMSGSIZE {
                SendErrorClass::TooLarge
            } else {
                SendErrorClass::IcmpDropped
            };
            assert_eq!(
                connected_send([Some(code), Some(code)]).final_error(),
                Some(expected),
                "errno {code}"
            );
        }
        // After the 0.5 ms wait of another error, EMSGSIZE is an ICMP that arrived meanwhile, not the MTU.
        let mut tries = [libc::ENOBUFS, libc::EMSGSIZE].into_iter();
        let waited = send_with_retry(|| Err(host_send_class(tries.next(), true)), |_| {});
        assert_eq!(waited.final_error(), Some(SendErrorClass::IcmpDropped));
        assert_eq!(
            host_send_class(Some(libc::ENOPROTOOPT), false),
            SendErrorClass::Other
        );
        assert_eq!(
            host_send_class(Some(libc::ECONNREFUSED), false),
            SendErrorClass::Temporary
        );
        assert_eq!(
            host_send_class(Some(libc::EMSGSIZE), false),
            SendErrorClass::TooLarge
        );
        assert_eq!(
            host_send_class(Some(libc::ENOBUFS), true),
            SendErrorClass::Overflow
        );
        assert_eq!(host_send_class(None, true), SendErrorClass::Other);
    }

    /// §5.16, the viewer's connected socket: the ICMP errnos its table already retries keep their classes, since
    /// the viewer reopens its socket after UNREACHABLE_REOPEN of unreachable sends (§6.3) and liveness ends an
    /// attempt whose host refuses; only the two the table made fatal take the host's immediate retry.
    #[cfg(unix)]
    #[test]
    fn a_viewer_send_retries_at_once_only_the_icmp_errnos_its_table_made_fatal() {
        for code in [libc::EHOSTUNREACH, libc::ENETUNREACH, libc::EHOSTDOWN] {
            assert_eq!(
                viewer_send_class(Some(code)),
                SendErrorClass::Unreachable,
                "errno {code}"
            );
        }
        for (code, class) in [
            (libc::ECONNREFUSED, SendErrorClass::Temporary),
            (libc::EADDRNOTAVAIL, SendErrorClass::AddressGone),
            (libc::ENOBUFS, SendErrorClass::Overflow),
            (libc::EBADF, SendErrorClass::Other),
            (libc::EMSGSIZE, SendErrorClass::Icmp { is_too_large: true }),
            (
                libc::ENOPROTOOPT,
                SendErrorClass::Icmp {
                    is_too_large: false,
                },
            ),
        ] {
            assert_eq!(viewer_send_class(Some(code)), class, "errno {code}");
        }
        assert_eq!(viewer_send_class(None), SendErrorClass::Other);
    }

    /// §5.16: a datagram above the local interface's MTU fails every send with EMSGSIZE, so the viewer's immediate
    /// retry fails too and the attempt ends with path_mtu, as before ICMP errors were retried.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_a_viewer_datagram_above_the_local_mtu_is_too_large() {
        let host = bind_host(loopback(), 0, false).unwrap();
        let viewer = connect_viewer(local(&host)).unwrap();
        // lo0's MTU is 16384; the viewer's sockets do not fragment (§5.3).
        let report = send_with_retry(
            || send_viewer(&viewer, &[0u8; 20_000]),
            |_| panic!("no 0.5 ms wait"),
        );
        assert_eq!(report.final_error(), Some(SendErrorClass::TooLarge));
    }

    /// The kernel behaviour the immediate retry relies on (§5.16): after an ICMP port unreachable for a connected
    /// host socket, the next send reports it once without sending, and the retry sends the datagram.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_a_pending_icmp_error_costs_an_immediate_retry_not_the_datagram() {
        for address in loopbacks() {
            let listener = bind_host(address, 0, false).unwrap();
            let closed = peer_on(address).local_addr().unwrap();
            let connected = connect_host(local(&listener), closed).unwrap();
            send_host(&connected, b"probe", None).unwrap();
            assert!(
                turns_readable(&connected),
                "{address}: port unreachable arrives"
            );
            let report = send_with_retry(
                || send_host(&connected, b"video", None),
                |_| panic!("no 0.5 ms wait"),
            );
            assert_eq!(
                report.errors,
                [
                    Some(SendErrorClass::Icmp {
                        is_too_large: false
                    }),
                    None
                ],
                "{address}"
            );
            assert!(report.delivered, "{address}");
        }
    }

    /// Waits up to 1 s for `socket` to turn readable, without consuming anything: a queued datagram or a pending
    /// socket error makes it so.
    #[cfg(target_os = "macos")]
    fn turns_readable(socket: &Socket) -> bool {
        use std::os::fd::AsRawFd;
        let mut poll = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: polls one valid descriptor.
        unsafe { libc::poll(&mut poll, 1, 1_000) == 1 }
    }

    #[cfg(target_os = "macos")]
    fn loopbacks() -> [IpAddr; 2] {
        [loopback(), IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)]
    }

    #[cfg(target_os = "macos")]
    fn local(socket: &Socket) -> SocketAddr {
        socket.local_addr().unwrap().as_socket().unwrap()
    }

    #[cfg(target_os = "macos")]
    fn peer_on(address: IpAddr) -> std::net::UdpSocket {
        std::net::UdpSocket::bind(SocketAddr::new(address, 0)).unwrap()
    }

    /// Every datagram queued on `socket`: (source, bytes).
    #[cfg(target_os = "macos")]
    fn drain(socket: &Socket) -> Vec<(SocketAddr, Vec<u8>)> {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut buffer = [0u8; 64];
        let mut got = Vec::new();
        while let Received::Datagram { length, source, .. } = receive(socket, &mut buffer) {
            got.push((source, buffer[..length].to_vec()));
        }
        got
    }

    /// §5.3 round 6, macOS: the listener's bind stays exclusive against sockets that do not ask to share, its
    /// connected socket binds beside it on the exact address and port, and the kernel hands the connected socket
    /// only its peer's datagrams and the listener everyone else's.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_a_connected_socket_shares_the_listener_port_and_takes_only_its_peer() {
        for address in loopbacks() {
            let listener = bind_host(address, 0, false).unwrap();
            let bound = local(&listener);
            let err = bind_host(address, bound.port(), false)
                .map(|_| ())
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AddrInUse, "{address}");
            let (peer, third) = (peer_on(address), peer_on(address));
            let connected = connect_host(bound, peer.local_addr().unwrap()).unwrap();
            assert_eq!(local(&connected), bound, "exact, never a wildcard");
            peer.send_to(b"peer", bound).unwrap();
            third.send_to(b"third", bound).unwrap();
            let peer_address = peer.local_addr().unwrap();
            let third_address = third.local_addr().unwrap();
            assert_eq!(drain(&connected), vec![(peer_address, b"peer".to_vec())]);
            assert_eq!(drain(&listener), vec![(third_address, b"third".to_vec())]);
            send_host(&connected, b"to-peer", None).unwrap();
            let mut buffer = [0u8; 16];
            peer.set_read_timeout(Some(std::time::Duration::from_secs(1)))
                .unwrap();
            let (length, from) = peer.recv_from(&mut buffer).unwrap();
            assert_eq!((&buffer[..length], from), (&b"to-peer"[..], bound));
        }
    }

    /// Between a new socket's bind and its connect, macOS hands it datagrams meant for the listener; they stay
    /// readable, with their real source, after the connect. So the host reads every socket of an attempt.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_datagrams_that_reach_a_socket_before_its_connect_stay_readable() {
        for address in loopbacks() {
            let listener = bind_host(address, 0, false).unwrap();
            let bound = local(&listener);
            let (peer, third) = (peer_on(address), peer_on(address));
            let beside = bind_beside(bound).unwrap();
            third.send_to(b"early", bound).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
            beside
                .connect(&SockAddr::from(peer.local_addr().unwrap()))
                .unwrap();
            let third_address = third.local_addr().unwrap();
            assert_eq!(drain(&beside), vec![(third_address, b"early".to_vec())]);
            assert!(drain(&listener).is_empty(), "{address}");
        }
    }

    /// The macOS waiter watches several sockets and stops watching one that is removed.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_waiter_watches_every_socket_it_is_given() {
        let first = bind_host(loopback(), 0, false).unwrap();
        let second = bind_host(loopback(), 0, false).unwrap();
        let sender = peer_on(loopback());
        let waiter = Waiter::new().unwrap();
        waiter.watch(Some(&first));
        waiter.watch_also(&second);
        sender.send_to(b"x", local(&second)).unwrap();
        assert!(waiter.wait(Some(1_000_000)).readable);
        assert!(matches!(
            receive(&second, &mut [0u8; 8]),
            Received::Datagram { .. }
        ));
        waiter.unwatch(&second);
        sender.send_to(b"y", local(&second)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(!waiter.wait(Some(20_000)).readable, "no longer watched");
        sender.send_to(b"z", local(&first)).unwrap();
        assert!(waiter.wait(Some(1_000_000)).readable);
    }

    /// A version 2 attempt's listeners share one port, and never hold it on some addresses while something else
    /// holds it on another: with the port taken on one address they all move to one ephemeral port where that
    /// is allowed, and none is bound where it is not.
    #[test]
    fn a_listener_set_never_holds_a_port_that_is_taken_on_one_of_its_addresses() {
        use std::net::{Ipv6Addr, UdpSocket};
        let addresses = [IpAddr::V6(Ipv6Addr::LOCALHOST), loopback()];
        // A port something else holds on the IPv4 address and nothing holds on the IPv6 one.
        let (taken, port) = (0..16)
            .find_map(|_| {
                let taken = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).ok()?;
                let port = taken.local_addr().ok()?.port();
                let is_free = UdpSocket::bind((Ipv6Addr::LOCALHOST, port)).is_ok();
                is_free.then_some((taken, port))
            })
            .expect("a port taken on one loopback address only");
        assert!(
            bind_host_set(&addresses, port, false).is_empty(),
            "no partial set"
        );
        let moved = bind_host_set(&addresses, port, true);
        let ports: Vec<Option<u16>> = moved.iter().map(|(_, socket)| bound_port(socket)).collect();
        assert_eq!(ports.len(), 2, "both addresses, on the ephemeral port");
        assert_eq!(ports[0], ports[1]);
        assert!(ports[0].is_some_and(|moved| moved != port && moved != 0));
        drop((taken, moved));
        let free = bind_host_set(&addresses, port, false);
        let ports: Vec<Option<u16>> = free.iter().map(|(_, socket)| bound_port(socket)).collect();
        assert_eq!(ports, vec![Some(port), Some(port)], "the preferred port");
    }

    #[test]
    fn waiter_wakes_on_data_wake_and_timeout() {
        let host = bind_host(loopback(), 0, false).unwrap();
        let address = host.local_addr().unwrap().as_socket().unwrap();
        let viewer = connect_viewer(address).unwrap();
        let waiter = Waiter::new().unwrap();
        waiter.watch(Some(&host));
        let started = crate::now_us();
        let woken = waiter.wait(Some(2_000));
        assert_eq!(woken, Woken::default());
        assert!(crate::now_us() - started >= 1_500);
        send_viewer(&viewer, b"hello").unwrap();
        let woken = waiter.wait(Some(1_000_000));
        assert!(woken.readable);
        let mut buffer = [0u8; 64];
        match receive(&host, &mut buffer) {
            Received::Datagram { length, .. } => assert_eq!(&buffer[..length], b"hello"),
            _ => panic!("expected a datagram"),
        }
        assert!(matches!(receive(&host, &mut buffer), Received::Empty));
        let waker = waiter.waker();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5));
            waker.wake();
        });
        let woken = waiter.wait(None);
        assert!(woken.woken);
        thread.join().unwrap();
        send_viewer(&viewer, &[0u8; 100]).unwrap();
        waiter.wait(Some(1_000_000));
        let mut small = [0u8; 50];
        assert!(matches!(receive(&host, &mut small), Received::Oversize));
    }
}
