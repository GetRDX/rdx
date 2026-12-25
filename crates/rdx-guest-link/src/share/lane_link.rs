//! The host's datagram lane to its relay (§10.3 and §8.3 of
//! `docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md`): prefers a direct
//! QUIC/WebTransport datagram lane (`/h/<token>`) when offered and built with
//! `webtransport-client`, falling back automatically to the TCP/WS lane (`/g/<id>?side=lane`) on
//! any QUIC failure or timeout.
//!
//! It runs on a task of its own, so that its dial never holds the session's loop: the session
//! hands it datagrams through a writer that holds at most [`LANE_WRITER`] and hears back that it
//! attached, each datagram from the page, and that it closed. Dropping the [`LaneLink`] stops the
//! task and closes the lane, so the lane never outlives the session that opened it.

#[cfg(feature = "webrtc-p2p")]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{net::SocketAddr, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use rdx_guest::p2p::{PunchDir, PunchKeys, PunchKind, PunchPacket};
use tokio::{net::UdpSocket, sync::mpsc, task::JoinHandle, time::timeout};
use tokio_tungstenite::tungstenite::Message;

use crate::{
    dial::CONNECT_LIMIT,
    lane::{HostCarrierOffer, LaneProof},
    p2p::is_transient_udp_error,
    wire,
};

/// Datagrams the host's lane writer holds at most (§8.3).
pub(super) const LANE_WRITER: usize = 64;
/// Datagrams from the page waiting for the session; past it the newest is dropped, as the path
/// would drop it. The page sends at most 500 a second through the relay (§11.2).
const FROM_LANE: usize = 256;

/// Why a lane ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LaneEnd {
    /// It did not open within CONNECT_LIMIT, or the relay refused it.
    Unopened,
    /// The relay closed it, or reading it failed.
    Closed,
    /// Writing to it failed.
    WriterFailed,
}

/// What the lane's task tells its session.
#[derive(Debug)]
pub(super) enum LaneEvent {
    Attached,
    Datagram(Vec<u8>),
    Ended(LaneEnd),
}

/// Which transport carries a session's datagram lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(super) enum LaneKind {
    /// Relayed through the splice (QUIC `/h/<token>` or WS `/g/<id>?side=lane`).
    Relayed,
    /// Direct bilateral UDP punch between host and native/CLI guest.
    DirectUdp,
    /// Direct WebRTC DataChannel (ICE + DTLS + SCTP) between host and browser.
    WebRtcDc,
}

/// Optional TCP/WS lane fallback (`/g/<id>?side=lane`) used by guest links when QUIC is
/// unavailable; absent on Web Connect sessions, which use QUIC-only lanes.
pub(super) struct WsLaneFallback {
    pub(super) url: String,
    pub(super) proof: LaneProof,
}

/// One lane, opened for one session from one offer or bilateral Direct UDP punch.
pub(super) struct LaneLink {
    writer: mpsc::Sender<Vec<u8>>,
    events: mpsc::Receiver<LaneEvent>,
    task: JoinHandle<()>,
    is_attached: bool,
    kind: LaneKind,
    /// An event read early by [`LaneLink::settle`], which [`LaneLink::next`] gives first.
    held: Option<LaneEvent>,
    /// Shared outgoing SCTP buffered-byte counter for WebRTC DataChannel backpressure.
    #[cfg(feature = "webrtc-p2p")]
    webrtc_buffered: Option<Arc<AtomicUsize>>,
    /// Count of datagrams dropped on `try_send` when the writer channel was full or closed.
    send_drops: AtomicU64,
}

impl Drop for LaneLink {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl LaneLink {
    /// Dials the lane on a task of its own — preferring QUIC/WebTransport when `quic` is present
    /// and falling back automatically to TCP/WS `ws_fallback` when provided; nothing here waits.
    pub(super) fn open(
        ws_fallback: Option<WsLaneFallback>,
        quic: Option<HostCarrierOffer>,
        allow_cert_pinning: bool,
    ) -> Self {
        let (writer, outgoing) = mpsc::channel(LANE_WRITER);
        let (told, events) = mpsc::channel(FROM_LANE);
        let task = tokio::spawn(run(ws_fallback, quic, allow_cert_pinning, outgoing, told));
        Self {
            writer,
            events,
            task,
            is_attached: false,
            kind: LaneKind::Relayed,
            held: None,
            #[cfg(feature = "webrtc-p2p")]
            webrtc_buffered: None,
            send_drops: AtomicU64::new(0),
        }
    }

    /// Attaches an already-punched Direct UDP socket as the session's datagram lane.
    /// Replies to authenticated punch pings (keeping NAT bindings warm and answering late peer
    /// pings) and forwards non-punch datagrams (`buf[0] != 0x00`) from `peer` to
    /// [`LaneEvent::Datagram`].
    pub(super) fn open_udp(
        socket: Arc<UdpSocket>,
        peer: SocketAddr,
        punch_keys: PunchKeys,
        attempt_id: u8,
    ) -> Self {
        crate::p2p::tune_udp_socket_buffers(&socket);
        let (writer, outgoing) = mpsc::channel(LANE_WRITER);
        let (told, events) = mpsc::channel(FROM_LANE);
        let task = tokio::spawn(run_udp(
            socket, peer, punch_keys, attempt_id, outgoing, told,
        ));
        Self {
            writer,
            events,
            task,
            is_attached: true,
            kind: LaneKind::DirectUdp,
            held: None,
            #[cfg(feature = "webrtc-p2p")]
            webrtc_buffered: None,
            send_drops: AtomicU64::new(0),
        }
    }

    /// In-memory attached lane backed directly by the `LANE_WRITER` channel for deterministic
    /// unit tests without OS socket I/O.
    #[cfg(test)]
    pub(super) fn in_memory() -> (Self, mpsc::Receiver<Vec<u8>>) {
        let (writer, outgoing) = mpsc::channel(LANE_WRITER);
        let (_told, events) = mpsc::channel(FROM_LANE);
        let task = tokio::spawn(std::future::pending::<()>());
        (
            Self {
                writer,
                events,
                task,
                is_attached: true,
                kind: LaneKind::DirectUdp,
                held: None,
                #[cfg(feature = "webrtc-p2p")]
                webrtc_buffered: None,
                send_drops: AtomicU64::new(0),
            },
            outgoing,
        )
    }

    /// Attaches an open browser WebRTC DataChannel (`str0m`) session as the session's datagram lane.
    #[cfg(feature = "webrtc-p2p")]
    pub(super) fn open_webrtc(session: crate::p2p_webrtc::WebRtcP2pSession) -> Self {
        let webrtc_buffered = session.buffered_bytes_handle();
        let (writer, outgoing) = mpsc::channel(LANE_WRITER);
        let (told, events) = mpsc::channel(FROM_LANE);
        let task = tokio::spawn(run_webrtc(session, outgoing, told));
        Self {
            writer,
            events,
            task,
            is_attached: true,
            kind: LaneKind::WebRtcDc,
            held: None,
            webrtc_buffered: Some(webrtc_buffered),
            send_drops: AtomicU64::new(0),
        }
    }

    pub(super) fn is_attached(&self) -> bool {
        self.is_attached
    }

    pub(super) fn kind(&self) -> LaneKind {
        self.kind
    }

    pub(super) fn is_direct(&self) -> bool {
        matches!(self.kind, LaneKind::DirectUdp | LaneKind::WebRtcDc)
    }

    /// The writer's free places now, reflecting WebRTC SCTP ceiling backpressure when active.
    /// Used by small high-priority packets (PING, AUDIO, NACK retx, INPUT_ACK).
    pub(super) fn room(&self) -> usize {
        let channel_room = self.writer.capacity();
        #[cfg(feature = "webrtc-p2p")]
        if let Some(buffered) = &self.webrtc_buffered {
            return webrtc_room(
                channel_room,
                buffered.load(Ordering::Acquire),
                crate::p2p_webrtc::WEBRTC_BACKPRESSURE_HIGH_WATER_BYTES,
            );
        }
        channel_room
    }

    /// The writer's free places for video bursts, bounding WebRTC SCTP queue headroom to
    /// `clamp(0.25 * pace_bps * rtt, 32 KiB, 128 KiB)` (64 KiB before RTT is measured).
    pub(super) fn room_for_bdp(&self, pace_bps: u64, rtt: Option<Duration>) -> usize {
        let channel_room = self.writer.capacity();
        #[cfg(feature = "webrtc-p2p")]
        if let Some(buffered) = &self.webrtc_buffered {
            let high_water = webrtc_high_water_bytes(pace_bps, rtt);
            return webrtc_room(channel_room, buffered.load(Ordering::Acquire), high_water);
        }
        #[cfg(not(feature = "webrtc-p2p"))]
        let _ = (pace_bps, rtt);
        channel_room
    }

    /// Hands one sealed datagram to the writer without waiting; false when it is full or gone.
    pub(super) fn send(&self, datagram: Vec<u8>) -> bool {
        if self.writer.try_send(datagram).is_ok() {
            true
        } else {
            self.send_drops.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    /// Takes the lane's word that it attached if it is already waiting, without waiting: the
    /// relay offers the page a carrier once it attached the lane, so a HELLO can come before the
    /// session's loop has read that word.
    pub(super) fn settle(&mut self) {
        if self.is_attached || self.held.is_some() {
            return;
        }
        match self.events.try_recv() {
            Ok(LaneEvent::Attached) => self.is_attached = true,
            Ok(other) => self.held = Some(other),
            Err(_) => {}
        }
    }

    /// The lane's next word.
    pub(super) async fn next(&mut self) -> LaneEvent {
        if let Some(held) = self.held.take() {
            return held;
        }
        let event = self
            .events
            .recv()
            .await
            .unwrap_or(LaneEvent::Ended(LaneEnd::Closed));
        if matches!(event, LaneEvent::Attached) {
            self.is_attached = true;
        }
        event
    }
}

async fn run(
    ws_fallback: Option<WsLaneFallback>,
    quic: Option<HostCarrierOffer>,
    allow_cert_pinning: bool,
    mut outgoing: mpsc::Receiver<Vec<u8>>,
    told: mpsc::Sender<LaneEvent>,
) {
    #[cfg(feature = "webtransport-client")]
    if let Some(offer) = quic {
        if let Ok(lane) = wire::connect_quic_lane(&offer, allow_cert_pinning).await {
            run_quic(lane, outgoing, told).await;
            return;
        }
    }
    #[cfg(not(feature = "webtransport-client"))]
    let _ = (quic, allow_cert_pinning);

    let Some(WsLaneFallback { url, proof }) = ws_fallback else {
        let _ = told.send(LaneEvent::Ended(LaneEnd::Unopened)).await;
        return;
    };

    let socket = match timeout(CONNECT_LIMIT, wire::connect_lane(&url, &proof)).await {
        Ok(Ok(socket)) => socket,
        Ok(Err(_)) | Err(_) => {
            let _ = told.send(LaneEvent::Ended(LaneEnd::Unopened)).await;
            return;
        }
    };
    if told.send(LaneEvent::Attached).await.is_err() {
        return;
    }
    let (mut write, mut read) = socket.split();
    let writing = async {
        while let Some(datagram) = outgoing.recv().await {
            if write.feed(Message::Binary(datagram.into())).await.is_err() {
                return LaneEnd::WriterFailed;
            }
            let mut batched = 1usize;
            while batched < 8 {
                let Ok(more) = outgoing.try_recv() else { break };
                if write.feed(Message::Binary(more.into())).await.is_err() {
                    return LaneEnd::WriterFailed;
                }
                batched += 1;
            }
            if write.flush().await.is_err() {
                return LaneEnd::WriterFailed;
            }
        }
        // The session dropped its writer: it is ending, and nobody hears this.
        LaneEnd::Closed
    };
    let reading = async {
        loop {
            match read.next().await {
                Some(Ok(Message::Binary(bytes))) => {
                    // A session behind loses the newest, as the path would.
                    let _ = told.try_send(LaneEvent::Datagram(bytes.to_vec()));
                }
                // Text and control frames on the lane are not datagrams (§10.3).
                Some(Ok(Message::Text(_) | Message::Ping(_) | Message::Pong(_))) => {}
                _ => return LaneEnd::Closed,
            }
        }
    };
    let ended = tokio::select! {
        ended = writing => ended,
        ended = reading => ended,
    };
    // The lane closes as the socket's halves drop at the end of this task.
    let _ = told.send(LaneEvent::Ended(ended)).await;
}

#[cfg(feature = "webtransport-client")]
async fn run_quic(
    lane: wire::QuicLane,
    mut outgoing: mpsc::Receiver<Vec<u8>>,
    told: mpsc::Sender<LaneEvent>,
) {
    if told.send(LaneEvent::Attached).await.is_err() {
        return;
    }
    let session = lane.session();
    let writing = async {
        while let Some(datagram) = outgoing.recv().await {
            if session.send_datagram(bytes::Bytes::from(datagram)).is_err() {
                lane.record_send_drop();
                return LaneEnd::WriterFailed;
            }
        }
        // The session dropped its writer: it is ending, and nobody hears this.
        LaneEnd::Closed
    };
    let reading = async {
        loop {
            match session.read_datagram().await {
                Ok(bytes) => {
                    // A session behind loses the newest, as the path would.
                    let _ = told.try_send(LaneEvent::Datagram(bytes.to_vec()));
                }
                Err(web_transport_quinn::SessionError::WebTransportError(
                    web_transport_quinn::WebTransportError::UnknownSession,
                )) => {}
                Err(_) => return LaneEnd::Closed,
            }
        }
    };
    let ended = tokio::select! {
        ended = writing => ended,
        ended = reading => ended,
    };
    let _ = told.send(LaneEvent::Ended(ended)).await;
}

async fn run_udp(
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    punch_keys: PunchKeys,
    attempt_id: u8,
    mut outgoing: mpsc::Receiver<Vec<u8>>,
    told: mpsc::Sender<LaneEvent>,
) {
    let canonical_peer = SocketAddr::new(peer.ip().to_canonical(), peer.port());
    let writing = async {
        while let Some(datagram) = outgoing.recv().await {
            if let Err(err) = socket.send_to(&datagram, peer).await {
                if is_transient_udp_error(err.kind()) {
                    continue;
                }
                return LaneEnd::WriterFailed;
            }
        }
        LaneEnd::Closed
    };
    let reading = async {
        let mut buf = [0u8; 2048];
        loop {
            match socket.recv_from(&mut buf).await {
                Ok((0, _)) => {}
                Ok((len, from)) if buf[0] == 0x00 => {
                    if let Some(packet) =
                        punch_keys.verify_punch(&buf[..len], attempt_id, PunchDir::GuestToHost)
                    {
                        if packet.kind == PunchKind::Ping {
                            let pong = punch_keys.encode_punch(PunchPacket {
                                kind: PunchKind::Pong,
                                attempt_id,
                                dir: PunchDir::HostToGuest,
                                nonce: packet.nonce,
                            });
                            let _ = socket.send_to(&pong, from).await;
                        }
                    }
                }
                Ok((len, from)) => {
                    let canonical_from = SocketAddr::new(from.ip().to_canonical(), from.port());
                    if canonical_from == canonical_peer {
                        let _ = told.try_send(LaneEvent::Datagram(buf[..len].to_vec()));
                    }
                }
                Err(err) if is_transient_udp_error(err.kind()) => {}
                Err(_) => return LaneEnd::Closed,
            }
        }
    };
    let ended = tokio::select! {
        ended = writing => ended,
        ended = reading => ended,
    };
    let _ = told.send(LaneEvent::Ended(ended)).await;
}

#[cfg(feature = "webrtc-p2p")]
async fn run_webrtc(
    mut session: crate::p2p_webrtc::WebRtcP2pSession,
    mut outgoing: mpsc::Receiver<Vec<u8>>,
    told: mpsc::Sender<LaneEvent>,
) {
    let ended = loop {
        tokio::select! {
            datagram = outgoing.recv() => match datagram {
                Some(bytes) => {
                    if matches!(
                        session.try_send_datagram(&bytes),
                        Err(crate::p2p_webrtc::WebRtcP2pError::Closed
                            | crate::p2p_webrtc::WebRtcP2pError::ChannelNotOpen)
                    ) {
                        break LaneEnd::WriterFailed;
                    }
                }
                None => break LaneEnd::Closed,
            },
            incoming = session.recv_datagram() => match incoming {
                Some(bytes) => {
                    let _ = told.try_send(LaneEvent::Datagram(bytes));
                }
                None => break LaneEnd::Closed,
            },
        }
    };
    session.close();
    let _ = told.send(LaneEvent::Ended(ended)).await;
}

/// Computes the BDP-bounded WebRTC SCTP backpressure high-water mark:
/// `clamp(0.25 * pace_bps * rtt, 32 KiB, 128 KiB)`, defaulting to 64 KiB until RTT is measured.
#[cfg(feature = "webrtc-p2p")]
pub(super) fn webrtc_high_water_bytes(pace_bps: u64, rtt: Option<Duration>) -> usize {
    let Some(rtt) = rtt else {
        return crate::p2p_webrtc::WEBRTC_BACKPRESSURE_DEFAULT_BYTES;
    };
    let quarter_bdp = u128::from(pace_bps).saturating_mul(rtt.as_micros()) / (8 * 4 * 1_000_000);
    usize::try_from(quarter_bdp).unwrap_or(usize::MAX).clamp(
        crate::p2p_webrtc::WEBRTC_BACKPRESSURE_MIN_BYTES,
        crate::p2p_webrtc::WEBRTC_BACKPRESSURE_HIGH_WATER_BYTES,
    )
}

/// Computes remaining datagram room for a WebRTC DataChannel lane by capping `channel_room`
/// against the remaining headroom below `high_water_bytes`, accounting for datagrams already
/// sitting in the lane's `mpsc` queue.
#[cfg(feature = "webrtc-p2p")]
fn webrtc_room(channel_room: usize, sctp_buffered_bytes: usize, high_water_bytes: usize) -> usize {
    let datagram_budget = usize::from(rdx_guest::datagram::MAX_DATAGRAM);
    let queued_in_channel = LANE_WRITER
        .saturating_sub(channel_room)
        .saturating_mul(datagram_budget);
    let total_buffered = sctp_buffered_bytes.saturating_add(queued_in_channel);
    let headroom_bytes = high_water_bytes.saturating_sub(total_buffered);
    channel_room.min(headroom_bytes / datagram_budget)
}

#[cfg(all(test, feature = "webrtc-p2p"))]
mod tests {
    use super::*;
    use crate::p2p_webrtc::{
        WEBRTC_BACKPRESSURE_DEFAULT_BYTES, WEBRTC_BACKPRESSURE_HIGH_WATER_BYTES,
        WEBRTC_BACKPRESSURE_MIN_BYTES,
    };

    #[test]
    fn webrtc_backpressure_throttles_room_at_bdp_bounded_high_water_mark() {
        let dg = usize::from(rdx_guest::datagram::MAX_DATAGRAM);
        let cap = WEBRTC_BACKPRESSURE_HIGH_WATER_BYTES;
        // Empty SCTP buffer at ceiling exposes full mpsc channel capacity.
        assert_eq!(webrtc_room(LANE_WRITER, 0, cap), LANE_WRITER);
        // Near the high-water mark, room shrinks to the remaining datagram budget.
        assert_eq!(webrtc_room(LANE_WRITER, cap - 3 * dg, cap), 3);
        // At or above the high-water mark, room closes to 0 to prevent silent ch.write drops.
        assert_eq!(webrtc_room(LANE_WRITER, cap, cap), 0);
        assert_eq!(webrtc_room(LANE_WRITER, cap + dg, cap), 0);
        // Datagrams already queued in the mpsc writer count toward the backpressure budget.
        assert_eq!(webrtc_room(LANE_WRITER - 4, cap - 4 * dg, cap), 0);

        // BDP-bounded high-water mark clamps to [32 KiB, 128 KiB] and defaults to 64 KiB.
        assert_eq!(
            webrtc_high_water_bytes(12_000_000, None),
            WEBRTC_BACKPRESSURE_DEFAULT_BYTES
        );
        assert_eq!(
            webrtc_high_water_bytes(5_000_000, Some(Duration::from_millis(20))),
            WEBRTC_BACKPRESSURE_MIN_BYTES
        );
        assert_eq!(
            webrtc_high_water_bytes(50_000_000, Some(Duration::from_millis(60))),
            93_750
        );
        assert_eq!(
            webrtc_high_water_bytes(200_000_000, Some(Duration::from_millis(100))),
            WEBRTC_BACKPRESSURE_HIGH_WATER_BYTES
        );
    }
}
