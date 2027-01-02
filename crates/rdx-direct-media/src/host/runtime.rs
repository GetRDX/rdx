//! The host controller's sockets and threads around the engine: one receive thread and one send thread per
//! attempt, waiting in `net::Waiter`. The engine lock is also the input lane's lock (§10.4).
//!
//! Consent (§6.4) is judged by what has arrived, not by what a thread has got round to reading: the timers run
//! on the receive thread and on the owner's, and each reads the attempt's sockets before it lets the consent
//! timer act.
//!
//! Sockets (§5.3): every attempt has an unconnected listener bound to the exact (target, port). A macOS host also
//! connects one socket to the validated source on the same exact address and port, and sends that source's
//! datagrams on it; everything else goes out on the listener. The receive thread reads every socket.
//!
//! A version 2 attempt has one such listener per address of the newest list the host sent, all on one port, and
//! no socket on any other address: that is what keeps a viewer from naming an address. A datagram is answered
//! from the listener it reached. When the host sends a newer list, the listeners on withdrawn addresses close
//! and the added addresses get one.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;
use std::time::Instant;

use socket2::{SockAddr, Socket};

use super::attempt::{Arrival, PendingShard, VideoBatchStep};
use super::engine::{ControlOutcome, EngineConfig, EngineOutput, HostEngine, Outgoing, Queued};
use super::mic::MicReceiver;
use super::{
    AdmitFrame, AudioSendError, EncodedFrame, EncodedFrameMeta, HostAction, HostBufPool,
    HostConfig, HostStats, PooledBuf, Wake,
};
use crate::addr::Interfaces;
use crate::consts::*;
use crate::fec::RsEncoder;
use crate::net::{self, Received, Waiter, Waker};
use crate::reason::Reason;
use crate::time::{now_us, InstantBase};

/// The longest a protocol thread sleeps without re-checking its stop flag.
const MAX_WAIT_US: i64 = 50 * MS;

struct Listener {
    local: Option<IpAddr>,
    socket: Socket,
    gso_disabled: AtomicBool,
}

/// An attempt's sockets: closed (None) only by `Runtime::join`, before the next bind.
struct Sockets {
    /// Version 1: the one listener, with no address. Version 2: one per listed address, each with its address,
    /// which the engine is told with every datagram it reads there.
    listeners: Vec<Listener>,
    /// The port every listener holds.
    port: u16,
    /// macOS: the socket connected to the validated source, with that source and the listener address it shares.
    connected: Option<Connected>,
    /// macOS: a second socket connected on the same `(local_ip, host_port)` 4-tuple tagged `NET_SERVICE_TYPE_VO`
    /// for AUDIO, HOST_ACK and GRANT so voice and control traffic take Wi-Fi `AC_VO` without video send-lock
    /// contention.
    #[cfg(target_os = "macos")]
    voice: Option<Connected>,
}

struct Connected {
    peer: SocketAddr,
    local: Option<IpAddr>,
    socket: Socket,
    gso_disabled: AtomicBool,
}

fn is_voice_packet(bytes: &[u8]) -> bool {
    matches!(
        bytes.get(1).copied(),
        Some(crate::wire::AUDIO | crate::wire::HOST_ACK | crate::wire::GRANT)
    )
}

impl Sockets {
    fn listener_entry(&self, local: Option<IpAddr>) -> Option<&Listener> {
        self.listeners
            .iter()
            .find(|listener| listener.local == local)
    }

    /// The listener a datagram from `local` leaves on: that address's, or the only one of a version 1 attempt.
    fn listener(&self, local: Option<IpAddr>) -> Option<&Socket> {
        self.listener_entry(local).map(|listener| &listener.socket)
    }

    /// The connected socket for `(local, destination)` and this datagram's packet type. On macOS, AUDIO,
    /// HOST_ACK and GRANT prefer the dedicated `NET_SERVICE_TYPE_VO` socket and fall back to `connected`.
    fn connected_for(
        &self,
        local: Option<IpAddr>,
        destination: SocketAddr,
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] bytes: &[u8],
    ) -> Option<&Connected> {
        #[cfg(target_os = "macos")]
        if is_voice_packet(bytes) {
            if let Some(voice) = self
                .voice
                .as_ref()
                .filter(|voice| voice.peer == destination && voice.local == local)
            {
                return Some(voice);
            }
        }
        self.connected
            .as_ref()
            .filter(|connected| connected.peer == destination && connected.local == local)
    }
}

/// Which socket of an attempt a receive reads.
#[derive(Clone, Copy)]
enum Which {
    /// By its place among the listeners, which a newer list can change between two reads.
    Listener(usize),
    Connected,
    #[cfg(target_os = "macos")]
    Voice,
}

/// Result of sending a burst of video datagrams off-lock.
enum BatchReports {
    AllOk,
    Detailed {
        items: [net::SendReport; MAX_BATCH_SHARDS],
        len: usize,
    },
}

struct AttemptIo {
    serial: u64,
    sockets: RwLock<Option<Sockets>>,
    deferred: Mutex<Vec<Outgoing>>,
    stop: AtomicBool,
    /// Per-packet outgoing ECT(1) state (used on Windows `WSASendMsg`; Unix marks at socket level).
    ect1: AtomicBool,
    /// The receive thread waits in it; a macOS runtime adds and removes connected sockets from any thread.
    receive_waiter: Waiter,
    receive_waker: Waker,
    send_waker: Waker,
}

impl AttemptIo {
    fn sockets(&self) -> std::sync::RwLockReadGuard<'_, Option<Sockets>> {
        self.sockets
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn sockets_mut(&self) -> std::sync::RwLockWriteGuard<'_, Option<Sockets>> {
        self.sockets
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// §5.3 sending rule: the connected socket for its peer, the listener with sendto for every other destination.
    /// A version 2 datagram leaves from the listener on `local`, and is dropped when that listener has closed.
    /// None when nothing was sent: the attempt's sockets are closed, or that one is.
    fn send(
        &self,
        local: Option<IpAddr>,
        destination: SocketAddr,
        bytes: &[u8],
    ) -> Option<net::SendReport> {
        let sockets = self.sockets();
        let sockets = sockets.as_ref()?;
        #[cfg(any(test, feature = "sim"))]
        let started = std::time::Instant::now();
        let connected = sockets.connected_for(local, destination, bytes);
        let voice = is_voice_packet(bytes);
        let report = match connected {
            Some(connected) => net::send_with_retry(
                || {
                    if voice {
                        net::send_host_voice(&connected.socket, bytes, None)
                    } else {
                        net::send_host(&connected.socket, bytes, None)
                    }
                },
                net::pause_us,
            ),
            None => {
                let listener = sockets.listener(local)?;
                let destination = SockAddr::from(destination);
                net::send_with_retry(
                    || {
                        if voice {
                            net::send_host_voice(listener, bytes, Some(&destination))
                        } else {
                            net::send_host(listener, bytes, Some(&destination))
                        }
                    },
                    net::pause_us,
                )
            }
        };
        #[cfg(any(test, feature = "sim"))]
        crate::sim::bench::record_send_call(connected.is_some(), started.elapsed());
        Some(report)
    }

    /// Sends a burst of sealed VIDEO / VIDEO_RETX datagrams under a single `sockets` read lock via
    /// `net::send_host_batch`, falling back to `net::send_with_retry` on partial send or error.
    fn send_batch(
        &self,
        local: Option<IpAddr>,
        destination: SocketAddr,
        packets: &[&[u8]],
    ) -> Option<BatchReports> {
        debug_assert!(packets.len() <= MAX_BATCH_SHARDS);
        let sockets = self.sockets();
        let sockets = sockets.as_ref()?;
        #[cfg(any(test, feature = "sim"))]
        let started = std::time::Instant::now();
        let connected = sockets
            .connected
            .as_ref()
            .filter(|connected| connected.peer == destination && connected.local == local);
        let to;
        let (socket, target, gso_disabled) = match connected {
            Some(connected) => (&connected.socket, None, &connected.gso_disabled),
            None => {
                let listener = sockets.listener_entry(local)?;
                to = SockAddr::from(destination);
                (&listener.socket, Some(&to), &listener.gso_disabled)
            }
        };
        let ect1 = self.ect1.load(Ordering::Acquire);
        let (sent, mut first_error) =
            net::send_host_batch(socket, packets, target, ect1, gso_disabled);
        let (result, attempted) = if first_error.is_none() && sent == packets.len() {
            (BatchReports::AllOk, packets.len())
        } else {
            let mut items = [net::SendReport::ok(); MAX_BATCH_SHARDS];
            let mut len = 0usize;
            if sent > 0 && len < MAX_BATCH_SHARDS {
                items[len] = net::SendReport::ok();
                len += 1;
            }
            let mut tried = 0usize;
            for packet in &packets[sent..] {
                let report = if let Some(err) = first_error.take() {
                    let mut pending = Some(err);
                    net::send_with_retry(
                        || match pending.take() {
                            Some(err) => Err(err),
                            None => net::send_host_ect1(socket, packet, target, ect1),
                        },
                        net::pause_us,
                    )
                } else {
                    net::send_with_retry(
                        || net::send_host_ect1(socket, packet, target, ect1),
                        net::pause_us,
                    )
                };
                tried += 1;
                let is_fatal = matches!(
                    report.final_error(),
                    Some(net::SendErrorClass::TooLarge | net::SendErrorClass::Other)
                );
                if len < MAX_BATCH_SHARDS {
                    items[len] = report;
                    len += 1;
                }
                if is_fatal {
                    break;
                }
            }
            (BatchReports::Detailed { items, len }, sent + tried)
        };
        #[cfg(any(test, feature = "sim"))]
        if attempted > 0 {
            let elapsed = started.elapsed();
            let per = elapsed / attempted as u32;
            let rem = elapsed - per * attempted as u32;
            crate::sim::bench::record_send_call(connected.is_some(), per + rem);
            for _ in 1..attempted {
                crate::sim::bench::record_send_call(connected.is_some(), per);
            }
        }
        #[cfg(not(any(test, feature = "sim")))]
        let _ = attempted;
        Some(result)
    }

    /// `send` for a datagram that never waits for room (the Direct audio design, §4.5): one try
    /// (`net::send_once`), which on a macOS host waits only for the socket's send lock. None when the attempt's sockets are closed: it has ended. A listener on `local` that
    /// closed while the others stay open is `AddressGone`: the attempt may still be running.
    fn send_now(
        &self,
        local: Option<IpAddr>,
        destination: SocketAddr,
        bytes: &[u8],
    ) -> Option<Result<(), net::SendErrorClass>> {
        let sockets = self.sockets();
        let sockets = sockets.as_ref()?;
        let connected = sockets.connected_for(local, destination, bytes);
        let (socket, to) = match connected {
            Some(connected) => (&connected.socket, None),
            None => match sockets.listener(local) {
                Some(listener) => (listener, Some(SockAddr::from(destination))),
                None => return Some(Err(net::SendErrorClass::AddressGone)),
            },
        };
        let voice = is_voice_packet(bytes);
        Some(net::send_once(|| {
            if voice {
                net::send_host_voice_now(socket, bytes, to.as_ref())
            } else {
                net::send_host_now(socket, bytes, to.as_ref())
            }
        }))
    }

    /// One nonblocking receive on `which`, with the listener address the engine is told for it; None when the
    /// attempt has no such socket.
    fn receive(&self, which: Which, buffer: &mut [u8]) -> Option<(Option<IpAddr>, Received)> {
        let sockets = self.sockets();
        let sockets = sockets.as_ref()?;
        let (local, socket) = match which {
            Which::Listener(index) => {
                let listener = sockets.listeners.get(index)?;
                (listener.local, &listener.socket)
            }
            Which::Connected => {
                let connected = sockets.connected.as_ref()?;
                (connected.local, &connected.socket)
            }
            #[cfg(target_os = "macos")]
            Which::Voice => {
                let voice = sockets.voice.as_ref()?;
                (voice.local, &voice.socket)
            }
        };
        Some((local, net::receive(socket, buffer)))
    }

    /// macOS (§5.3, §6.3): a socket connected to the newly validated `peer` on the exact address and port of the
    /// listener that validated it replaces the previous connected socket, which is closed, alongside a matching
    /// `NET_SERVICE_TYPE_VO` socket for voice and control replies. When it cannot be opened, the listener keeps
    /// sending. A source is validated on the receive thread or on the owner's (when it reads for the consent
    /// timer), and `join` runs on the owner's thread and closes the sockets after joining the receive thread, so
    /// no socket opened here outlives the attempt.
    #[cfg(target_os = "macos")]
    fn follow(&self, local: Option<IpAddr>, peer: SocketAddr) {
        let Some(address) = self
            .sockets()
            .as_ref()
            .and_then(|sockets| sockets.listener(local)?.local_addr().ok()?.as_socket())
        else {
            return;
        };
        let Ok(socket) = net::connect_host(address, peer) else {
            return;
        };
        let voice_socket = net::connect_host_voice(address, peer).ok();
        let (previous, previous_voice) = {
            let mut sockets = self.sockets_mut();
            // The list may have changed while the socket was opened: without its listener there is nothing
            // to connect beside.
            let Some(sockets) = sockets
                .as_mut()
                .filter(|sockets| sockets.listener(local).is_some())
            else {
                return;
            };
            self.receive_waiter.watch_also(&socket);
            let previous = sockets.connected.replace(Connected {
                peer,
                local,
                socket,
                gso_disabled: AtomicBool::new(false),
            });
            if let Some(old) = &previous {
                self.receive_waiter.unwatch(&old.socket);
            }
            let previous_voice = match voice_socket {
                Some(voice) => {
                    self.receive_waiter.watch_also(&voice);
                    sockets.voice.replace(Connected {
                        peer,
                        local,
                        socket: voice,
                        gso_disabled: AtomicBool::new(false),
                    })
                }
                None => sockets.voice.take(),
            };
            if let Some(old) = &previous_voice {
                self.receive_waiter.unwatch(&old.socket);
            }
            (previous, previous_voice)
        };
        drop(previous);
        drop(previous_voice);
    }

    /// Windows and Linux hosts keep one unconnected socket per listener (§5.3).
    #[cfg(not(target_os = "macos"))]
    fn follow(&self, _local: Option<IpAddr>, _peer: SocketAddr) {}

    /// Direct v2 ECN: sets or clears outgoing ECT(1) on the attempt's video socket (the connected
    /// socket on macOS when present, and the listener on `local` for unconnected/fallback sends).
    /// Never marks the macOS voice socket.
    fn set_ecn(&self, local: Option<IpAddr>, enabled: bool) {
        self.ect1.store(enabled, Ordering::Release);
        let sockets = self.sockets();
        let Some(sockets) = sockets.as_ref() else {
            return;
        };
        if let Some(connected) = sockets
            .connected
            .as_ref()
            .filter(|connected| connected.local == local)
        {
            let _ = net::set_ect1(&connected.socket, connected.peer.is_ipv4(), enabled);
        }
        if let Some(listener) = sockets.listener(local) {
            let is_ipv4 = local.as_ref().map(IpAddr::is_ipv4).unwrap_or_else(|| {
                listener
                    .local_addr()
                    .ok()
                    .and_then(|addr| addr.as_socket())
                    .is_none_or(|addr| addr.is_ipv4())
            });
            let _ = net::set_ect1(listener, is_ipv4, enabled);
        }
    }

    fn has_listener(&self, index: usize) -> bool {
        self.sockets()
            .as_ref()
            .is_some_and(|sockets| index < sockets.listeners.len())
    }

    /// Closes the listener on `local` after its receive failed.
    fn close_listener(&self, local: Option<IpAddr>) {
        let mut sockets = self.sockets_mut();
        let Some(sockets) = sockets.as_mut() else {
            return;
        };
        sockets.listeners.retain(|listener| {
            let keeps = listener.local != local;
            if !keeps {
                self.receive_waiter.unwatch(&listener.socket);
            }
            keeps
        });
    }

    /// Version 2: the host sent a newer list. Every socket on an address outside it closes, so the attempt
    /// answers on none of them from now on, and each address the attempt has no listener on gets one on the
    /// attempt's port when it is assigned and can be bound. One that cannot be simply has none.
    fn relist(&self, addresses: &[IpAddr], interfaces: &dyn Interfaces) {
        let mut sockets = self.sockets_mut();
        let Some(sockets) = sockets.as_mut() else {
            return;
        };
        let is_listed =
            |local: &Option<IpAddr>| local.is_some_and(|local| addresses.contains(&local));
        if let Some(connected) = sockets
            .connected
            .take_if(|connected| !is_listed(&connected.local))
        {
            self.receive_waiter.unwatch(&connected.socket);
        }
        #[cfg(target_os = "macos")]
        if let Some(voice) = sockets.voice.take_if(|voice| !is_listed(&voice.local)) {
            self.receive_waiter.unwatch(&voice.socket);
        }
        sockets.listeners.retain(|listener| {
            let keeps = is_listed(&listener.local);
            if !keeps {
                self.receive_waiter.unwatch(&listener.socket);
            }
            keeps
        });
        for address in addresses {
            if sockets.listener(Some(*address)).is_some() || !interfaces.is_assigned(*address) {
                continue;
            }
            if let Ok(socket) = net::bind_host_at(*address, sockets.port) {
                self.receive_waiter.watch_also(&socket);
                sockets.listeners.push(Listener {
                    local: Some(*address),
                    socket,
                    gso_disabled: AtomicBool::new(false),
                });
            }
        }
        // A waiter that is already waiting may not know the new listeners yet.
        self.receive_waker.wake();
    }

    /// Closes every socket of the attempt, once no send or receive uses one; later ones find none.
    fn close(&self) {
        let mut sockets = self.sockets_mut();
        if sockets.is_some() {
            self.receive_waiter.watch(None);
        }
        *sockets = None;
    }
}

pub(crate) struct Shared {
    engine: Mutex<HostEngine>,
    /// Reusable Reed-Solomon encoder for frame parity; never locked while holding `engine`.
    rs_encoder: Mutex<RsEncoder>,
    buf_pool: Arc<Mutex<HostBufPool>>,
    /// Which addresses are assigned to an interface that is up: asked when an offer is accepted, before a
    /// version 2 source is validated, and when a newer list adds listeners.
    interfaces: Box<dyn Interfaces>,
    ready: AtomicBool,
    /// A send failed and no send has succeeded since (§5.16): successes are then reported too.
    send_failing: AtomicBool,
    wake: Wake,
    admission: Wake,
    attempts: Mutex<Vec<Arc<AttemptIo>>>,
    /// The attempt AUDIO may go to, as of the last step; 0 for none (serials start at 1).
    audio_attempt: AtomicU64,
    /// Active attempt pre-FEC shard loss level (`f64::to_bits`), read lock-free by the audio lane.
    audio_p_level_bits: AtomicU64,
    /// Whether 20 ms low-data Opus mode is enabled on the engine, read lock-free by the audio lane.
    audio_low_data: AtomicBool,
    /// Optional wake callback fired outside all locks when MIC_AUDIO frames enter the receiver queue.
    mic_wake: RwLock<Option<Wake>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, HostEngine> {
        self.engine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Runs `step` under the engine lock, then sends its datagrams and calls the wakes outside it.
    fn run<R>(&self, step: impl FnOnce(&mut HostEngine) -> R) -> R {
        let (value, out, has_work) = {
            let mut engine = self.lock();
            let before = engine.action_len();
            let value = step(&mut engine);
            let out = std::mem::take(&mut engine.out);
            self.ready.store(engine.is_ready(), Ordering::Release);
            self.send_failing
                .store(engine.is_send_failing(), Ordering::Release);
            let now = now_us();
            let audio_attempt = engine.audio_attempt(now).unwrap_or(0);
            self.audio_attempt.store(audio_attempt, Ordering::Release);
            self.audio_p_level_bits
                .store(engine.audio_loss_level(now).to_bits(), Ordering::Release);
            self.audio_low_data
                .store(engine.audio_low_data_enabled(), Ordering::Release);
            (value, out, engine.action_len() > before)
        };
        self.dispatch(out);
        if has_work {
            (self.wake)();
        }
        value
    }

    fn io(&self, serial: u64) -> Option<Arc<AttemptIo>> {
        let attempts = self
            .attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        attempts.iter().find(|io| io.serial == serial).cloned()
    }

    fn dispatch(&self, out: EngineOutput) {
        if let Some((serial, addresses)) = &out.relisted {
            if let Some(io) = self.io(*serial) {
                io.relist(addresses, &*self.interfaces);
            }
        }
        if let Some((serial, local, peer)) = out.validated {
            if let Some(io) = self.io(serial) {
                io.follow(local, peer);
            }
        }
        if let Some((serial, local, enabled)) = out.ecn_mark {
            if let Some(io) = self.io(serial) {
                io.set_ecn(local, enabled);
            }
        }
        let now = now_us();
        for outgoing in out.datagrams {
            let Some(io) = self.io(outgoing.serial) else {
                continue;
            };
            if outgoing.not_before > now {
                io.deferred
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(outgoing);
                continue;
            }
            let Some(report) = io.send(outgoing.local, outgoing.destination, &outgoing.bytes)
            else {
                continue;
            };
            if self.needs_report(report) {
                let serial = outgoing.serial;
                self.run(|engine| engine.on_send_report(now_us(), serial, report));
            }
        }
        if out.wake_sender {
            if let Some(io) = self.live_io() {
                io.send_waker.wake();
            }
        }
        if out.admission_opened {
            (self.admission)();
        }
        if out.wake_mic {
            let wake = self
                .mic_wake
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(wake) = wake {
                wake();
            }
        }
    }

    fn live_io(&self) -> Option<Arc<AttemptIo>> {
        let serial = self.lock().live_serial()?;
        self.io(serial)
    }

    /// Failures always reach the engine; a success only while it tracks a failing period.
    fn needs_report(&self, report: net::SendReport) -> bool {
        report != net::SendReport::ok() || self.send_failing.load(Ordering::Acquire)
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Reads what has arrived on the sockets of attempt `serial` on the calling thread, beside its receive
    /// thread and without waiting for it: only nonblocking receives, and the engine lock taken per datagram as
    /// the receive thread takes it. Two readers can hand over two datagrams in the other order, which is
    /// what a network may do to them too.
    ///
    /// Two narrow races remain, and both fail closed:
    /// - A reader that has dequeued a datagram but not yet taken the engine lock holds a packet nobody else
    ///   can read. If the other thread judges consent meanwhile, it judges without that packet, and may pause
    ///   for a silence one packet short; the packet then unpauses with a key frame. Consent is never extended
    ///   by it.
    /// - Two CHALLENGE_ACKs from two sources, validated on two threads, reach `follow` in either order, so the
    ///   connected socket can end up on the older of the two peers while the engine holds the newer. Datagrams
    ///   for the newer peer then leave on the listener (§5.3's rule for every other destination) and its own
    ///   packets arrive there; nothing goes to an address the engine does not hold as validated.
    fn hear(&self, serial: u64) {
        let Some(io) = self.io(serial) else {
            return;
        };
        let mut buffer = vec![0u8; DATAGRAM_LAN as usize + 1];
        // A socket error has failed the attempt in the engine, where the caller's timers find it.
        let _ = drain_all(self, &io, &mut buffer);
    }

    pub(crate) fn audio_attempt(&self) -> Option<u64> {
        Some(self.audio_attempt.load(Ordering::Acquire)).filter(|serial| *serial != 0)
    }

    pub(crate) fn audio_loss_level(&self) -> f64 {
        f64::from_bits(self.audio_p_level_bits.load(Ordering::Acquire))
    }

    pub(crate) fn audio_low_data_enabled(&self) -> bool {
        self.audio_low_data.load(Ordering::Acquire)
    }

    /// `AudioSink::send`: sealed under the engine lock, given to the attempt's socket after it is let go, and
    /// never waited for beyond the socket's own send lock (`net::send_host_now`). What no socket took is counted
    /// as dropped.
    pub(crate) fn send_audio(&self, attempt: u64, body: &[u8]) -> Result<(), AudioSendError> {
        let outgoing = self.run(|engine| engine.send_audio(now_us(), attempt, body))?;
        let sent = self
            .io(outgoing.serial)
            .and_then(|io| io.send_now(outgoing.local, outgoing.destination, &outgoing.bytes));
        let refused = match sent {
            Some(Ok(())) => return Ok(()),
            Some(Err(refusal)) => AudioSendError::of_send(refusal),
            // The attempt's sockets closed after the seal: it has ended.
            None => AudioSendError::Stale,
        };
        self.lock().audio_unsent(outgoing.bytes.len());
        Err(refused)
    }

    pub(crate) fn submit(&self, frame: EncodedFrame) -> bool {
        let meta = frame.meta();
        self.submit_slice(&frame.data, meta)
    }

    pub(crate) fn submit_slice(&self, data: &[u8], meta: EncodedFrameMeta) -> bool {
        let Some((serial, shard_size, preview_layout)) =
            self.lock().shard_size_and_layout(meta.width, meta.height)
        else {
            return false;
        };
        let admit = AdmitFrame::build_slice(
            &meta,
            data,
            shard_size,
            preview_layout,
            Some(&self.buf_pool),
        );
        let k = admit.k;
        let Some((id, m, blob)) =
            self.run(|engine| engine.admit_with_layout(now_us(), serial, admit))
        else {
            return false;
        };
        if m > 0 {
            let parity_vec = self
                .rs_encoder
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .encode_parity(&blob, k, m, shard_size);
            let parity = PooledBuf::from_vec(parity_vec, Some(Arc::clone(&self.buf_pool)));
            self.run(|engine| engine.attach_parity(serial, id, parity));
        }
        true
    }
}

pub(crate) struct Runtime {
    shared: Arc<Shared>,
    preferred_port: u16,
    ephemeral_fallback: bool,
    threads: Vec<(u64, Vec<JoinHandle<()>>)>,
    base: InstantBase,
    /// The port the latest accepted attempt's socket is bound to.
    #[cfg(feature = "sim")]
    bound_port: Option<u16>,
    /// Harnesses with a proxy in front of the socket: the port DM_ANSWER names instead of the bound one.
    advertised_port: Option<u16>,
}

impl Runtime {
    pub fn new(config: HostConfig, interfaces: Box<dyn Interfaces>) -> Self {
        Self::new_for(crate::DmVersion::V1, config, interfaces)
    }

    /// A runtime whose engine speaks exactly `version`.
    pub fn new_for(
        version: crate::DmVersion,
        config: HostConfig,
        interfaces: Box<dyn Interfaces>,
    ) -> Self {
        let engine_config = EngineConfig {
            enabled: config.enabled,
            allow_loopback: false,
            encoders: config.encoders,
        };
        let engine = match version {
            crate::DmVersion::V1 => HostEngine::new(engine_config, config.input),
            crate::DmVersion::V2 => HostEngine::standalone(engine_config, config.input),
        };
        let shared = Arc::new(Shared {
            engine: Mutex::new(engine),
            rs_encoder: Mutex::new(RsEncoder::new()),
            buf_pool: Arc::new(Mutex::new(HostBufPool::default())),
            interfaces,
            ready: AtomicBool::new(false),
            send_failing: AtomicBool::new(false),
            wake: config.wake,
            admission: config.admission,
            attempts: Mutex::new(Vec::new()),
            audio_attempt: AtomicU64::new(0),
            audio_p_level_bits: AtomicU64::new(0.0f64.to_bits()),
            audio_low_data: AtomicBool::new(false),
            mic_wake: RwLock::new(None),
        });
        Self {
            shared,
            preferred_port: config.preferred_port,
            ephemeral_fallback: config.ephemeral_fallback,
            threads: Vec::new(),
            base: InstantBase::now(),
            #[cfg(feature = "sim")]
            bound_port: None,
            advertised_port: None,
        }
    }

    pub fn shared(&self) -> Arc<Shared> {
        self.shared.clone()
    }

    pub fn set_allow_loopback(&mut self, allow: bool) {
        self.shared.lock().set_allow_loopback(allow);
    }

    #[cfg(feature = "sim")]
    pub fn set_advertised_port(&mut self, port: Option<u16>) {
        self.advertised_port = port;
    }

    #[cfg(feature = "sim")]
    pub fn bound_port(&self) -> Option<u16> {
        self.bound_port
    }

    pub fn allow_target(&mut self, address: IpAddr) {
        self.shared.lock().allow_target(address);
    }

    pub fn set_binding(&mut self, binding: [u8; 32]) -> Result<(), crate::v2::BindingError> {
        self.shared.lock().set_binding(binding)
    }

    pub fn set_paths(&mut self, entries: &[crate::PathEntry]) -> Result<(), crate::PathsError> {
        self.shared
            .run(|engine| engine.set_paths(now_us(), entries))
    }

    pub fn send_grant(&mut self, grant: [u8; 24]) -> Result<(), crate::GrantError> {
        self.shared.run(|engine| engine.send_grant(now_us(), grant))
    }

    pub fn control(&mut self, message: &[u8]) {
        let shared = self.shared.clone();
        let outcome = shared.run(|engine| engine.control(now_us(), message, &*shared.interfaces));
        if let ControlOutcome::Bind(pending) = outcome {
            // §12.2: the superseded attempt's socket is closed and its threads joined before the new bind.
            self.join_all();
            let listeners = self.bind(&pending);
            let port = listeners
                .first()
                .and_then(|(_, socket)| net::bound_port(socket));
            #[cfg(feature = "sim")]
            {
                self.bound_port = port;
            }
            let advertised = port.map(|port| self.advertised_port.unwrap_or(port));
            let serial = self
                .shared
                .run(|engine| engine.complete_offer(now_us(), *pending, advertised));
            if let (Some(serial), Some(port)) = (serial, port) {
                self.start(serial, listeners, port);
            }
        }
        if let Some(io) = self.shared.live_io() {
            io.receive_waker.wake();
        }
    }

    /// The listeners of an accepted offer (§3.9): the one on the target a version 1 offer named, or one per
    /// address of a version 2 offer's list on one port. Empty when none binds.
    fn bind(&self, pending: &super::engine::PendingOffer) -> Vec<(Option<IpAddr>, Socket)> {
        let (port, fallback) = (self.preferred_port, self.ephemeral_fallback);
        if pending.is_listed() {
            return net::bind_host_set(&pending.targets, port, fallback)
                .into_iter()
                .map(|(address, socket)| (Some(address), socket))
                .collect();
        }
        pending
            .targets
            .first()
            .and_then(|target| net::bind_host(*target, port, fallback).ok())
            .map(|socket| (None, socket))
            .into_iter()
            .collect()
    }

    fn start(&mut self, serial: u64, listeners: Vec<(Option<IpAddr>, Socket)>, port: u16) {
        let (Ok(receive_waiter), Ok(send_waiter)) = (Waiter::new(), Waiter::new()) else {
            self.shared
                .run(|engine| engine.fail_attempt(now_us(), serial, Reason::InternalError));
            return;
        };
        for (_, listener) in &listeners {
            receive_waiter.watch_also(listener);
        }
        let io = Arc::new(AttemptIo {
            serial,
            sockets: RwLock::new(Some(Sockets {
                listeners: listeners
                    .into_iter()
                    .map(|(local, socket)| Listener {
                        local,
                        socket,
                        gso_disabled: AtomicBool::new(false),
                    })
                    .collect(),
                port,
                connected: None,
                #[cfg(target_os = "macos")]
                voice: None,
            })),
            deferred: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            ect1: AtomicBool::new(false),
            receive_waker: receive_waiter.waker(),
            receive_waiter,
            send_waker: send_waiter.waker(),
        });
        self.shared
            .attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(io.clone());
        let receive = {
            let (shared, io) = (self.shared.clone(), io.clone());
            std::thread::Builder::new()
                .name("rdx-dm-host-recv".into())
                .spawn(move || receive_loop(shared, io))
        };
        let send = {
            let (shared, io) = (self.shared.clone(), io.clone());
            std::thread::Builder::new()
                .name("rdx-dm-host-send".into())
                .spawn(move || send_loop(shared, io, send_waiter))
        };
        let handles: Vec<JoinHandle<()>> = [receive, send].into_iter().flatten().collect();
        let spawned = handles.len() == 2;
        self.threads.push((serial, handles));
        if !spawned {
            self.shared
                .run(|engine| engine.fail_attempt(now_us(), serial, Reason::InternalError));
        }
    }

    /// Joins a stopped attempt's threads and closes every one of its sockets, after its deferred CLOSE copies went
    /// out (each on the socket the sending rule picks). Nothing of the attempt holds its port afterwards (§12.2).
    fn join(&mut self, serial: u64) {
        let io = self.shared.io(serial);
        if let Some(io) = &io {
            io.stop.store(true, Ordering::Release);
            io.receive_waker.wake();
            io.send_waker.wake();
        }
        if let Some(index) = self.threads.iter().position(|(id, _)| *id == serial) {
            let (_, handles) = self.threads.remove(index);
            for handle in handles {
                let _ = handle.join();
            }
        }
        if let Some(io) = io {
            let deferred = std::mem::take(
                &mut *io
                    .deferred
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            for outgoing in deferred {
                let wait = outgoing.not_before - now_us();
                if wait > 0 {
                    net::pause_us(wait);
                }
                let _ = io.send(outgoing.local, outgoing.destination, &outgoing.bytes);
            }
            io.close();
            let mut attempts = self
                .shared
                .attempts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            attempts.retain(|other| other.serial != serial);
        }
    }

    fn join_all(&mut self) {
        let live = self.shared.lock().live_serial();
        let serials: Vec<u64> = self
            .threads
            .iter()
            .map(|(serial, _)| *serial)
            .filter(|s| Some(*s) != live)
            .collect();
        for serial in serials {
            self.join(serial);
        }
    }

    pub fn poll(&mut self) -> Option<HostAction> {
        // The instant up to which this thread has read the live attempt's sockets, for one run of the timers.
        let mut heard = None;
        loop {
            // A waiting address list goes out here and nowhere else: on the owner's thread, which is also the
            // one that accepts offers, so no list is ever queued between an offer's acceptance and its answer.
            let step = self.shared.run(|engine| {
                let now = now_us();
                engine.send_paths(now);
                // §6.4: consent is judged by what has arrived, and the receive thread may be behind (a slow
                // send, a loaded machine). So this thread never lets the consent timer act on what it has
                // not read: it leaves the lock, reads, and judges at the instant it found the timer due.
                match (heard.take(), engine.consent_due(now)) {
                    (None, Some(serial)) => return Err((serial, now)),
                    (read_until, _) => engine.on_timer_heard(now, read_until.unwrap_or(now)),
                }
                Ok(engine.pop())
            });
            match step {
                Err((serial, due_at)) => {
                    self.shared.hear(serial);
                    heard = Some(due_at);
                }
                Ok(item) => match item? {
                    Queued::Join(serial) => self.join(serial),
                    Queued::Action(action) => return Some(action),
                },
            }
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let engine = self.shared.lock();
        if engine.has_actions() {
            return Some(Instant::now());
        }
        [engine.next_timer(), engine.paths_due()]
            .into_iter()
            .flatten()
            .min()
            .map(|at| self.base.to_instant(at))
    }

    pub fn encoder_failed(&mut self) {
        self.shared.run(|engine| engine.encoder_failed(now_us()));
    }

    pub fn begin_layout(&mut self) -> u16 {
        self.shared.lock().begin_layout()
    }

    pub fn enable_quality(&mut self) {
        self.shared.run(|engine| engine.enable_quality(now_us()));
    }

    pub fn set_quality(&mut self, request: rdx_input::quality::Request) {
        self.shared
            .run(|engine| engine.set_quality(now_us(), request));
    }

    pub fn set_capture(&mut self, capture: super::Capture) {
        self.shared
            .run(|engine| engine.set_capture(now_us(), capture));
    }

    pub fn enable_audio(&mut self) {
        self.shared.run(HostEngine::enable_audio);
    }

    pub fn enable_ecn(&mut self) {
        self.shared.run(HostEngine::enable_ecn);
    }

    pub fn enable_compact_ping(&mut self) {
        self.shared.run(HostEngine::enable_compact_ping);
    }

    pub fn enable_adaptive_fec(&mut self) {
        self.shared.run(HostEngine::enable_adaptive_fec);
    }

    pub fn enable_unpadded_shards(&mut self) {
        self.shared.run(HostEngine::enable_unpadded_shards);
    }

    pub fn enable_audio_low_data(&mut self) {
        self.shared.run(HostEngine::enable_audio_low_data);
    }

    pub fn audio_low_data_enabled(&self) -> bool {
        self.shared.lock().audio_low_data_enabled()
    }

    pub fn set_takes_mic(&mut self, takes: bool) {
        self.shared.run(|engine| engine.set_takes_mic(takes));
    }

    pub fn takes_mic(&self) -> bool {
        self.shared.lock().takes_mic()
    }

    pub fn take_mic_receiver(&mut self) -> Option<MicReceiver> {
        self.shared.lock().take_mic_receiver()
    }

    pub fn set_mic_wake(&mut self, wake: Option<Wake>) {
        let previous = {
            let mut slot = self
                .shared
                .mic_wake
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::replace(&mut *slot, wake)
        };
        drop(previous);
    }

    pub fn set_audio(&mut self, shared: bool) {
        self.shared.run(|engine| engine.set_audio(now_us(), shared));
    }

    pub fn encoder_load(&mut self, submitted: u64, replaced_pending: u64) {
        self.shared
            .run(|engine| engine.encoder_load(now_us(), submitted, replaced_pending));
    }

    pub fn stop(&mut self) {
        self.shared.run(|engine| engine.end_session(now_us()));
    }

    pub fn is_presenting(&self) -> bool {
        self.shared.lock().is_presenting()
    }

    pub fn stats(&self) -> HostStats {
        self.shared.lock().stats(now_us())
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.shared.run(|engine| engine.end_session(now_us()));
        let serials: Vec<u64> = self.threads.iter().map(|(serial, _)| *serial).collect();
        for serial in serials {
            self.join(serial);
        }
    }
}

fn wait_for(waiter: &Waiter, deadline: Option<i64>) {
    let timeout = deadline.map_or(MAX_WAIT_US, |at| (at - now_us()).clamp(0, MAX_WAIT_US));
    if timeout > 0 {
        waiter.wait(Some(timeout));
    }
}

fn receive_loop(shared: Arc<Shared>, io: Arc<AttemptIo>) {
    net::raise_thread_priority();
    #[cfg(any(test, feature = "sim"))]
    let _cpu = crate::sim::bench::ExitRecord::start();
    let datagram_size = DATAGRAM_LAN as usize;
    let mut buffer = vec![0u8; datagram_size + 1];
    while !io.stop.load(Ordering::Acquire) {
        let deadline = shared.lock().next_timer();
        wait_for(&io.receive_waiter, deadline);
        if io.stop.load(Ordering::Acquire) {
            break;
        }
        // §6.4: what arrived by this instant is read below, so consent is judged at it and not at the later
        // moment the timers run.
        let heard = now_us();
        if !drain_all(&shared, &io, &mut buffer) {
            return;
        }
        shared.run(|engine| engine.on_timer_heard(now_us(), heard));
    }
}

/// When a datagram counts as heard for consent (§6.4): its kernel receive time, however old, and the time it was
/// dequeued when the kernel gave none or gave a later one. §11.2's arrival time takes the dequeue time for a
/// stamp more than 1 s old, which would credit a packet that waited through a long stall of this process as
/// if it had just arrived; for consent an old stamp stays old, so it can only fail closed.
pub(super) fn consent_time(kernel_us: Option<i64>, dequeued_us: i64) -> i64 {
    kernel_us.map_or(dequeued_us, |kernel| kernel.min(dequeued_us))
}

/// Feeds the engine what is queued on every socket of the attempt, without blocking. False when the attempt
/// failed with socket_error.
fn drain_all(shared: &Shared, io: &AttemptIo, buffer: &mut [u8]) -> bool {
    if !drain(shared, io, Which::Connected, buffer) {
        return false;
    }
    #[cfg(target_os = "macos")]
    if !drain(shared, io, Which::Voice, buffer) {
        return false;
    }
    // Every listener in turn. A newer list can close or add one meanwhile; the next round reads what this one
    // missed.
    let mut index = 0;
    while io.has_listener(index) {
        if !drain(shared, io, Which::Listener(index), buffer) {
            return false;
        }
        index += 1;
    }
    true
}

/// Feeds up to 256 datagrams queued on one socket to the engine, with their sources and the listener address they
/// reached. The socket lock is not held while the engine runs: a validation there opens a connected socket. False
/// when the attempt failed with socket_error.
fn drain(shared: &Shared, io: &AttemptIo, which: Which, buffer: &mut [u8]) -> bool {
    for _ in 0..256 {
        let Some((local, received)) = io.receive(which, buffer) else {
            break;
        };
        match received {
            Received::Datagram {
                length,
                source,
                kernel_us,
                ..
            } => {
                let now = now_us();
                let arrival = Arrival {
                    at: net::arrival_time(kernel_us, now),
                    heard: consent_time(kernel_us, now),
                };
                #[cfg(any(test, feature = "sim"))]
                crate::sim::bench::record_receive_delay(kernel_us, now);
                let (serial, bytes) = (io.serial, &mut buffer[..length]);
                shared.run(|engine| {
                    let interfaces = &*shared.interfaces;
                    engine.on_received(now, arrival, serial, local, source, bytes, interfaces)
                });
            }
            Received::Empty => break,
            Received::Oversize | Received::Temporary => {}
            Received::Failed => {
                let serial = io.serial;
                // One of several listeners that is not the attempt's own: it closes and the attempt goes on.
                if !shared.lock().is_attempt_local(serial, local) {
                    io.close_listener(local);
                    break;
                }
                shared.run(|engine| engine.fail_attempt(now_us(), serial, Reason::SocketError));
                return false;
            }
        }
    }
    true
}

fn send_loop(shared: Arc<Shared>, io: Arc<AttemptIo>, waiter: Waiter) {
    net::raise_thread_priority();
    #[cfg(any(test, feature = "sim"))]
    let _cpu = crate::sim::bench::ExitRecord::start();
    let mut descriptors: Vec<PendingShard> = Vec::with_capacity(MAX_BATCH_SHARDS);
    let mut buffers: Vec<Vec<u8>> = (0..MAX_BATCH_SHARDS)
        .map(|_| Vec::with_capacity(DATAGRAM_LAN as usize))
        .collect();
    while !io.stop.load(Ordering::Acquire) {
        let serial = io.serial;
        match shared.run(|engine| engine.next_video_batch(now_us(), serial, &mut descriptors)) {
            VideoBatchStep::Batch(batch) => {
                let count = descriptors.len();
                for (desc, buf) in descriptors.iter().zip(buffers.iter_mut()) {
                    let header = crate::wire::Header {
                        packet_type: desc.packet_type,
                        conn_id: batch.viewer_conn_id,
                        pn: desc.pn,
                    };
                    let payload = &desc.source[desc.offset..desc.offset + desc.len];
                    let body_len = SHARD_HEADER_LEN + desc.len;
                    crate::wire::seal_shard(
                        &batch.key,
                        header,
                        &desc.shard_header,
                        payload,
                        body_len,
                        buf,
                    );
                }
                // Release Arc references to frame blobs/parity before sending or waiting.
                descriptors.clear();
                let mut slices: [&[u8]; MAX_BATCH_SHARDS] = [&[]; MAX_BATCH_SHARDS];
                for (slot, buf) in slices.iter_mut().zip(buffers.iter()).take(count) {
                    *slot = buf.as_slice();
                }
                let Some(reports) = io.send_batch(batch.local, batch.destination, &slices[..count])
                else {
                    break;
                };
                match reports {
                    BatchReports::AllOk => {
                        if shared.needs_report(net::SendReport::ok()) {
                            shared.run(|engine| {
                                engine.on_send_report(now_us(), serial, net::SendReport::ok())
                            });
                        }
                    }
                    BatchReports::Detailed { items, len } => {
                        for &report in &items[..len] {
                            if shared.needs_report(report) {
                                shared
                                    .run(|engine| engine.on_send_report(now_us(), serial, report));
                            }
                        }
                    }
                }
            }
            VideoBatchStep::Wait(at) => {
                let wait = at - now_us();
                if wait <= SPIN_BELOW {
                    net::pause_us(wait.max(0));
                } else {
                    // Wake early and spin the last SPIN_BELOW, so timer lateness does not stretch the pace.
                    waiter.wait(Some((wait - SPIN_BELOW).min(MAX_WAIT_US)));
                }
            }
            VideoBatchStep::Idle => {
                waiter.wait(Some(MAX_WAIT_US));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::HostConfig;
    use crate::CodecSet;

    #[test]
    fn set_mic_wake_drops_previous_wake_outside_lock() {
        let mut runtime = Runtime::new_for(
            crate::DmVersion::V2,
            HostConfig {
                enabled: false,
                preferred_port: 0,
                ephemeral_fallback: true,
                wake: Arc::new(|| {}),
                admission: Arc::new(|| {}),
                input: None,
                encoders: CodecSet::H264_ONLY,
            },
            Box::new(crate::addr::SystemInterfaces),
        );

        struct CheckUnlockedOnDrop {
            shared: Arc<Shared>,
            unlocked_on_drop: Arc<AtomicBool>,
        }
        impl Drop for CheckUnlockedOnDrop {
            fn drop(&mut self) {
                if self.shared.mic_wake.try_write().is_ok() {
                    self.unlocked_on_drop.store(true, Ordering::Release);
                }
            }
        }

        let unlocked_on_drop = Arc::new(AtomicBool::new(false));
        let guard = CheckUnlockedOnDrop {
            shared: Arc::clone(&runtime.shared),
            unlocked_on_drop: Arc::clone(&unlocked_on_drop),
        };
        runtime.set_mic_wake(Some(Arc::new(move || {
            let _keep = &guard;
        })));
        runtime.set_mic_wake(None);
        assert!(
            unlocked_on_drop.load(Ordering::Acquire),
            "previous mic Wake must be dropped after releasing mic_wake RwLockWriteGuard"
        );
    }
}
