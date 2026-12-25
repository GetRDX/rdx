//! The TCP connect of a request to a host.

use std::{io, net::SocketAddr, time::Duration};
use tokio::{
    net::{TcpSocket, TcpStream},
    time::{timeout_at, Instant},
};

const KEEPALIVE_IDLE: Duration = Duration::from_secs(5);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);

/// Enables TCP keepalive with short idle and probe intervals on a session stream so half-open
/// sockets (for example after an iOS app suspends or a network switches without FIN) fail promptly.
/// Unsupported OS options fall back to plain `SO_KEEPALIVE` and never fail the connection.
pub(crate) fn enable_keepalive(stream: &TcpStream) {
    let sock = socket2::SockRef::from(stream);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL);
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
    let keepalive = keepalive.with_retries(3);
    if sock.set_tcp_keepalive(&keepalive).is_err() {
        let _ = sock.set_keepalive(true);
    }
}

/// Why a connect made no stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unconnected {
    /// The address answered that nothing listens there.
    Refused,
    /// Nothing answered by the deadline.
    Silent,
    /// Any other failure.
    Failed,
}

/// How a connect waits for its SYN to be answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Syn {
    /// One SYN, given the whole window, and a refusal is the answer as soon as it comes: for a
    /// list, where a quick answer matters more than a SYN lost on the way.
    Once,
    /// As the system sends it, again where it goes unanswered: before a join, where one lost
    /// SYN must not fail it. On Windows a refusal is then heard only after about two seconds.
    AsTheSystemSends,
}

/// Connects to `address` by `deadline`, sending its SYN as `syn` says.
pub(crate) async fn connect(
    address: SocketAddr,
    deadline: Instant,
    syn: Syn,
) -> Result<TcpStream, Unconnected> {
    let attempt = timeout_at(deadline, attempt(address, deadline, syn))
        .await
        .map_err(|_| Unconnected::Silent)?;
    attempt.map_err(|error| match error.kind() {
        io::ErrorKind::ConnectionRefused => Unconnected::Refused,
        // Where the system gives up on the connection by itself, nothing answered it either.
        io::ErrorKind::TimedOut => Unconnected::Silent,
        _ => Unconnected::Failed,
    })
}

async fn attempt(address: SocketAddr, deadline: Instant, syn: Syn) -> io::Result<TcpStream> {
    let socket = if address.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    #[cfg(windows)]
    if syn == Syn::Once {
        windows::one_syn_for_the_window(&socket, deadline);
    }
    // Other systems report a refusal as it comes, and send a SYN again by themselves, so both
    // ways connect alike there.
    #[cfg(not(windows))]
    let _ = (deadline, syn);
    let stream = socket.connect(address).await?;
    enable_keepalive(&stream);
    Ok(stream)
}

#[cfg(windows)]
mod windows {
    use std::{ffi::c_void, mem::size_of, os::windows::io::AsRawSocket, ptr};
    use tokio::{net::TcpSocket, time::Instant};
    use windows_sys::Win32::Networking::WinSock::{
        WSAIoctl, SIO_TCP_INITIAL_RTO, SOCKET, TCP_INITIAL_RTO_NO_SYN_RETRANSMISSIONS,
        TCP_INITIAL_RTO_PARAMETERS,
    };

    /// Windows answers a refused SYN by sending it again, for about two seconds, so a refused
    /// address would read as one that is slow. With no SYN retransmissions a refusal ends the
    /// connect at once, and a first timeout as long as what is left of the window gives the
    /// one SYN all of it, so a host whose answer takes longer than a second is still reached.
    /// Where Windows does not take the setting, the connect goes on as Windows makes it (the
    /// crate keeps no log to note that in).
    pub(super) fn one_syn_for_the_window(socket: &TcpSocket, deadline: Instant) {
        let window = deadline
            .saturating_duration_since(Instant::now())
            .as_millis();
        let parameters = TCP_INITIAL_RTO_PARAMETERS {
            // At least a millisecond: 0 asks for the system's default.
            Rtt: window.clamp(1, u128::from(u16::MAX)) as u16,
            // mstcpip.h defines it as (UCHAR)-2, which windows-sys types as a u16.
            MaxSynRetransmissions: TCP_INITIAL_RTO_NO_SYN_RETRANSMISSIONS as u8,
        };
        let mut returned = 0;
        // SAFETY: the socket is open for the whole call, the input is a live
        // TCP_INITIAL_RTO_PARAMETERS of the size given, and there is no output buffer and no
        // overlapped I/O.
        let _ = unsafe {
            WSAIoctl(
                socket.as_raw_socket() as SOCKET,
                SIO_TCP_INITIAL_RTO,
                ptr::from_ref(&parameters).cast::<c_void>(),
                size_of::<TCP_INITIAL_RTO_PARAMETERS>() as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
                None,
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::net::TcpListener;

    /// Windows sends a refused SYN again for about two seconds, which a list must not wait out.
    #[tokio::test]
    async fn a_refused_connect_is_heard_at_once() {
        for local in ["127.0.0.1:0", "[::1]:0"] {
            let closed = TcpListener::bind(local)
                .await
                .unwrap()
                .local_addr()
                .unwrap();
            let started = Instant::now();
            let result = connect(closed, started + Duration::from_secs(3), Syn::Once).await;
            assert_eq!(result.err(), Some(Unconnected::Refused), "{local}");
            assert!(
                started.elapsed() < Duration::from_millis(500),
                "{local}: {:?}",
                started.elapsed()
            );
        }
    }

    /// One SYN is given the whole window, so a host whose answer takes longer than the
    /// default first timeout (one second on Windows) is still reached.
    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "needs a network that drops what is sent to 192.0.2.1, as the development PC's does"]
    async fn a_silent_address_is_given_the_whole_window() {
        let window = Duration::from_millis(2500);
        let started = Instant::now();
        let silent = "192.0.2.1:49379".parse().unwrap();
        let result = connect(silent, started + window, Syn::Once).await;
        assert_eq!(result.err(), Some(Unconnected::Silent));
        // Windows may give up a little before the window ends (it has been seen to by 0.15 ms),
        // which still sets one SYN given the window apart from the one-second default.
        let timer_slack = Duration::from_millis(100);
        let waited = started.elapsed();
        assert!(waited >= window - timer_slack, "{waited:?}");
    }

    #[tokio::test]
    async fn dialed_session_sockets_enable_tcp_keepalive() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let stream = connect(addr, Instant::now() + Duration::from_secs(3), Syn::Once)
            .await
            .expect("connected");
        let _server = accept.await.unwrap();
        assert!(
            socket2::SockRef::from(&stream)
                .keepalive()
                .expect("keepalive query"),
            "SO_KEEPALIVE was not enabled on dialed stream"
        );
    }
}
