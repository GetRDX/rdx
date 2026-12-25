//! Component measurements for the loopback bench (§16.5): AEAD and FEC cost per packet, the protocol threads' timer
//! wake error on the real waiter, and CPU per protocol thread, recorded when each thread exits.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use crate::consts::HEADER_LEN;
use crate::crypto::PacketKey;
use crate::net::{self, Waiter};
use crate::rng::Rng;
use crate::time::now_us;
use crate::wire::{seal_packet, Header};

/// Nanoseconds per packet to seal and to open one datagram of `datagram_size` bytes.
pub fn aead_ns_per_packet(packets: usize, datagram_size: usize) -> (f64, f64) {
    let key = PacketKey::new(crate::v2::DmVersion::V1, &[7; 32], &[9; 12]);
    let body = vec![0x5au8; datagram_size - crate::consts::OVERHEAD];
    let mut copies: Vec<Vec<u8>> = (0..packets)
        .map(|_| Vec::with_capacity(datagram_size))
        .collect();
    let started = Instant::now();
    for (pn, sealed) in copies.iter_mut().enumerate() {
        let header = Header {
            packet_type: crate::wire::VIDEO,
            conn_id: 1,
            pn: pn as u64,
        };
        seal_packet(&key, header, &body, body.len(), sealed);
    }
    let seal_ns = started.elapsed().as_nanos() as f64 / packets as f64;
    let started = Instant::now();
    for (pn, packet) in copies.iter_mut().enumerate() {
        let (clear, rest) = packet.split_at_mut(HEADER_LEN);
        assert!(key.core().open(pn as u64, clear, rest).is_some(), "opens");
    }
    let open_ns = started.elapsed().as_nanos() as f64 / packets as f64;
    (seal_ns, open_ns)
}

/// Nanoseconds per shard to compute parity for frames of `k` data shards with `m` parity shards, and to
/// reconstruct such a frame with its first `m` data shards missing.
pub fn fec_ns_per_shard(k: usize, m: usize, shard_size: usize, rounds: usize) -> (f64, f64) {
    let mut rng = Rng::new(1);
    let data = rng.bytes(k * shard_size);
    let started = Instant::now();
    let mut parity = Vec::new();
    for _ in 0..rounds {
        parity = crate::fec::encode_parity(&data, k, m, shard_size);
    }
    let encode_ns = started.elapsed().as_nanos() as f64 / (rounds * (k + m)) as f64;
    let lost = m.min(k);
    let started = Instant::now();
    for _ in 0..rounds {
        let mut shards: Vec<Option<Box<[u8]>>> = data
            .chunks_exact(shard_size)
            .chain(parity.chunks_exact(shard_size))
            .map(|shard| Some(shard.into()))
            .collect();
        for shard in shards.iter_mut().take(lost) {
            *shard = None;
        }
        let rebuilt = crate::fec::reconstruct(k, m, shard_size, &shards);
        assert!(rebuilt.is_some(), "reconstructs");
    }
    let reconstruct_ns = started.elapsed().as_nanos() as f64 / (rounds * (k + m)) as f64;
    (encode_ns, reconstruct_ns)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimerReport {
    pub samples: usize,
    /// Wake time minus deadline, microseconds.
    pub p50_us: f64,
    pub p90_us: f64,
    pub p99_us: f64,
    pub max_us: f64,
    /// Windows: the waiter got a CREATE_WAITABLE_TIMER_HIGH_RESOLUTION timer. Always true elsewhere.
    pub high_resolution: bool,
}

/// The protocol threads' wait (§5.3) on a thread with their priority: `samples` timed waits of 0.5-5 ms, each
/// measured as the wake time minus its deadline.
pub fn timer_jitter(samples: usize, seed: u64) -> std::io::Result<TimerReport> {
    std::thread::Builder::new()
        .name("rdx-dm-timer-bench".into())
        .spawn(move || {
            net::raise_thread_priority();
            let waiter = Waiter::new()?;
            let mut rng = Rng::new(seed);
            let mut errors: Vec<f64> = Vec::with_capacity(samples);
            for _ in 0..samples {
                let timeout = 500 + rng.below(4_500) as i64;
                let deadline = now_us() + timeout;
                waiter.wait(Some(timeout));
                errors.push((now_us() - deadline) as f64);
            }
            errors.sort_by(f64::total_cmp);
            let at = |q: f64| errors[((errors.len() - 1) as f64 * q).round() as usize];
            Ok(TimerReport {
                samples,
                p50_us: at(0.5),
                p90_us: at(0.9),
                p99_us: at(0.99),
                max_us: at(1.0),
                high_resolution: waiter.is_high_resolution(),
            })
        })?
        .join()
        .unwrap_or_else(|_| Err(std::io::Error::other("timer bench thread panicked")))
}

/// CPU time of the calling thread, microseconds.
pub fn thread_cpu_us() -> Option<i64> {
    net::thread_cpu_us()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadCpu {
    pub name: String,
    pub cpu_us: i64,
    pub wall_us: i64,
}

static EXITED: Mutex<Vec<ThreadCpu>> = Mutex::new(Vec::new());

/// Held by each protocol thread: records its CPU when the thread exits, however it exits.
pub(crate) struct ExitRecord(i64);

impl ExitRecord {
    pub(crate) fn start() -> Self {
        Self(now_us())
    }
}

impl Drop for ExitRecord {
    fn drop(&mut self) {
        record_thread_exit(self.0);
    }
}

fn record_thread_exit(started_us: i64) {
    let name = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_string();
    if let Some(cpu_us) = net::thread_cpu_us() {
        let entry = ThreadCpu {
            name,
            cpu_us,
            wall_us: now_us() - started_us,
        };
        EXITED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(entry);
    }
}

/// Dequeue time minus kernel receive time of received datagrams (§11.2), and the count without a kernel time.
static RECEIVE_DELAYS: Mutex<(Vec<i64>, u64)> = Mutex::new((Vec::new(), 0));
const RECEIVE_DELAYS_KEPT: usize = 1 << 20;

pub(crate) fn record_receive_delay(kernel_us: Option<i64>, dequeued_us: i64) {
    let mut delays = RECEIVE_DELAYS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match kernel_us {
        Some(kernel) if delays.0.len() < RECEIVE_DELAYS_KEPT => delays.0.push(dequeued_us - kernel),
        Some(_) => {}
        None => delays.1 += 1,
    }
}

/// The receive delays recorded since the last call, and how many datagrams had no kernel time.
pub fn take_receive_delays() -> (Vec<i64>, u64) {
    std::mem::take(
        &mut *RECEIVE_DELAYS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
}

/// The host's send calls (§16.5): count and total nanoseconds, on the listener and on connected sockets.
static SEND_CALLS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(crate) fn record_send_call(connected: bool, elapsed: std::time::Duration) {
    let base = if connected { 2 } else { 0 };
    SEND_CALLS[base].fetch_add(1, Ordering::Relaxed);
    SEND_CALLS[base + 1].fetch_add(elapsed.as_nanos() as u64, Ordering::Relaxed);
}

/// Send calls of one kind of socket since the last `take_send_calls`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SendCalls {
    pub count: u64,
    pub total_ns: u64,
}

impl SendCalls {
    pub fn mean_us(&self) -> Option<f64> {
        (self.count > 0).then_some(self.total_ns as f64 / self.count as f64 / 1000.0)
    }
}

/// (listener with sendto, connected socket with send) since the last call.
pub fn take_send_calls() -> (SendCalls, SendCalls) {
    let take = |index: usize| SEND_CALLS[index].swap(0, Ordering::Relaxed);
    let listener = SendCalls {
        count: take(0),
        total_ns: take(1),
    };
    let connected = SendCalls {
        count: take(2),
        total_ns: take(3),
    };
    (listener, connected)
}

/// The CPU of every protocol thread that exited since the last call.
pub fn take_thread_cpu() -> Vec<ThreadCpu> {
    std::mem::take(
        &mut *EXITED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measurements_run() {
        let (seal, open) = aead_ns_per_packet(200, 1400);
        assert!(seal > 0.0 && open > 0.0);
        let (encode, reconstruct) = fec_ns_per_shard(16, 4, 1352, 3);
        assert!(encode > 0.0 && reconstruct > 0.0);
        let timers = timer_jitter(20, 3).expect("waiter");
        assert_eq!(timers.samples, 20);
        assert!(thread_cpu_us().is_some());
    }
}
