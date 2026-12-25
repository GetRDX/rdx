//! The proxy forwards a datagram at once even when it arrives while the delivery thread is sending. This is its
//! own test binary, so no other test shares the machine with it: its judgment rests on how long a loopback hop
//! takes, which parallel tests in a crowded binary skew.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use rdx_direct_media::now_us;
use rdx_direct_media::sim::{Impairment, UdpProxy};

/// The delivery thread's poll, `POLL` in `src/sim/proxy.rs` (private there).
const POLL: Duration = Duration::from_millis(20);

fn loopback() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn echo_server() -> (UdpSocket, SocketAddr) {
    let server = UdpSocket::bind((loopback(), 0)).expect("server");
    server
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    let address = server.local_addr().expect("address");
    (server, address)
}

/// A missed wakeup strands the tail of a burst until the next poll, so each burst is followed by a gap that
/// no later arrival fills.
const BURST: usize = 8;
const BURSTS: usize = 640;
/// Rounds the test may run before it gives up.
const ROUNDS: usize = 2;
/// Bursts one round may have with a late datagram: one scheduling stall.
const MOST_LATE_BURSTS: usize = 1;

/// What one round saw, by burst.
#[derive(Debug)]
struct Round {
    late_bursts: usize,
    late_datagrams: usize,
    worst_us: i64,
    p50_us: i64,
}

impl Round {
    /// Judges `(burst, delay)` pairs against `bound`.
    fn of(seen: &[(u64, i64)], bound: i64) -> Round {
        let mut delays: Vec<i64> = seen.iter().map(|(_, delay)| *delay).collect();
        delays.sort_unstable();
        let mut late_in_burst = [false; BURSTS];
        for (burst, delay) in seen {
            if *delay >= bound {
                late_in_burst[*burst as usize] = true;
            }
        }
        Round {
            late_bursts: late_in_burst.iter().filter(|late| **late).count(),
            late_datagrams: delays.iter().filter(|delay| **delay >= bound).count(),
            worst_us: delays[delays.len() - 1],
            p50_us: delays[delays.len() / 2],
        }
    }
}

/// Sends bursts through a clean proxy, each followed by a quiet gap longer than the poll, and returns each
/// datagram's burst index and delay. A datagram carries its send stamp and its burst index.
fn clean_proxy_delays() -> Vec<(u64, i64)> {
    let (server, upstream) = echo_server();
    let proxy =
        UdpProxy::start(loopback(), Impairment::clean(), Impairment::clean(), 3).expect("proxy");
    proxy.set_upstream(upstream);
    let client = UdpSocket::bind((loopback(), 0)).expect("client");
    client.connect(proxy.address()).expect("connect");
    let receiver = std::thread::spawn(move || {
        let mut buffer = [0u8; 64];
        let mut seen = Vec::new();
        while seen.len() < BURSTS * BURST {
            let Ok(length) = server.recv(&mut buffer) else {
                break;
            };
            assert_eq!(length, 40);
            let sent = i64::from_be_bytes(buffer[..8].try_into().expect("stamp"));
            let burst = u64::from_be_bytes(buffer[8..16].try_into().expect("burst"));
            seen.push((burst, now_us() - sent));
        }
        seen
    });
    for index in 0..BURSTS * BURST {
        let mut datagram = [0u8; 40];
        datagram[..8].copy_from_slice(&now_us().to_be_bytes());
        datagram[8..16].copy_from_slice(&((index / BURST) as u64).to_be_bytes());
        client.send(&datagram).expect("send");
        if index % BURST == BURST - 1 {
            std::thread::sleep(POLL + Duration::from_millis(5));
        }
    }
    let seen = receiver.join().expect("receiver");
    assert_eq!(seen.len(), BURSTS * BURST, "every datagram arrives");
    seen
}

/// A clean profile adds no delay: a datagram that arrives while the delivery thread is sending must not wait
/// for the next poll.
#[test]
fn a_clean_proxy_forwards_every_datagram_promptly() {
    // The bug strands a burst's tail until the poll. How often depends on the machine and its load: 85 to
    // 157 of 320 datagrams per 40 bursts on the machine first measured; on an M3 Max runner (measured
    // 2026-11-16), 2 to 30 of every 640 bursts, fewer the quieter the machine, and now and then a round with
    // 1 or none. The fixed proxy delayed none of more than 10,000 bursts by the bound (its worst was 13 ms).
    // A scheduling stall delays the one burst it covers, so a round tolerates one late burst and a stalled
    // round runs once more. So on that runner the bug is caught in most runs, not every one (4 of 5 at
    // load 3). The median is the same with and without the bug, so no round is skipped for it.
    let bound = POLL.as_micros() as i64 * 3 / 4;
    let mut rounds = Vec::new();
    for _ in 0..ROUNDS {
        let round = Round::of(&clean_proxy_delays(), bound);
        if round.late_bursts <= MOST_LATE_BURSTS {
            return;
        }
        rounds.push((
            round.late_bursts,
            round.late_datagrams,
            round.worst_us,
            round.p50_us,
        ));
    }
    panic!(
        "every round had bursts whose datagrams waited {bound} us or more: rounds (late bursts, late datagrams, worst us, p50 us) {rounds:?}"
    );
}
