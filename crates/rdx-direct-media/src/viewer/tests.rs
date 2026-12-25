//! Viewer endpoint tests.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::*;
use crate::codec::{CodecSet, VideoCodec};
use crate::fec::{encode_parity, RsDecoder};
use crate::host::{EncodedFrame, HostAction, HostConfig, HostController, HostInputSink};
use crate::rdxi;
use crate::wire::{FramePrefix, ShardHeader, FLAG_KEY, FLAG_PARITY};

struct RecordingInput(Mutex<Sender<(u8, Instant)>>);
impl HostInputSink for RecordingInput {
    fn forward(&self, rdxi: &[u8], _latest: bool) -> bool {
        if let Some(&tag) = rdxi.last() {
            let _ = self.0.lock().unwrap().send((tag, Instant::now()));
        }
        true
    }
}

/// Brings up a loopback host and viewer endpoint until the input lane is ready and settled.
fn presenting_pair() -> (HostController, ViewerEndpoint, Receiver<(u8, Instant)>) {
    let probe = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("ephemeral port");
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let (tx, rx) = channel();
    let mut host = HostController::new(HostConfig {
        enabled: true,
        preferred_port: port,
        ephemeral_fallback: true,
        wake: Arc::new(|| {}),
        admission: Arc::new(|| {}),
        input: Some(Arc::new(RecordingInput(Mutex::new(tx)))),
        encoders: CodecSet::H264_ONLY,
    });
    host.set_allow_loopback(true);
    host.allow_target(IpAddr::V4(Ipv4Addr::LOCALHOST));

    let (frame_tx, frame_rx) = channel();
    let frame_tx = Mutex::new(frame_tx);
    let viewer = ViewerEndpoint::new(
        ALLOW_LOOPBACK | WANT_INPUT_LANE,
        Box::new(move |frame| {
            let _ = frame_tx.lock().unwrap().send(frame.frame_id);
        }),
        Box::new(|_, _| {}),
    )
    .expect("viewer endpoint");

    let offer = viewer
        .offer(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
        .expect("offer");
    host.control(&offer);
    let sink = host.frame_sink();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut ready = false;
    let mut capturing = false;
    let mut sent_frame = false;
    while Instant::now() < deadline && !ready {
        while let Some(action) = host.poll() {
            match action {
                HostAction::SendControl(bytes) => {
                    let _ = viewer.control(&bytes);
                }
                HostAction::StartCapture { .. } => capturing = true,
                _ => {}
            }
        }
        while let Some(message) = viewer.take_control() {
            host.control(&message);
        }
        if capturing && !sent_frame && sink.ready() {
            let now = crate::time::now_us();
            sent_frame = sink.submit(EncodedFrame {
                codec: VideoCodec::H264,
                data: vec![0x5a; 2_000],
                key: true,
                recovery: false,
                capture_us: now - 1_000,
                encoded_us: now,
                width: 1280,
                height: 720,
            });
        }
        while let Ok(frame_id) = frame_rx.try_recv() {
            let now = crate::time::now_us();
            let _ = viewer.decoded(frame_id, now, false);
            let _ = viewer.presented(frame_id, now, now);
        }
        if viewer
            .send_input(&rdxi::packet(rdxi::TYPE_MOVE, 0x01))
            .is_ok()
        {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(ready, "input lane became ready");
    // Drain the probe move and let the viewer receive thread settle into an idle wait.
    std::thread::sleep(Duration::from_millis(25));
    while rx.try_recv().is_ok() {}
    (host, viewer, rx)
}

/// Issue #814: `ViewerEndpoint::send_input()` must wake the receive thread when input arms an earlier
/// deadline (such as a deferred pointer move coalesced by `POINTER_INTERVAL = 2 ms`). On a quiet screen,
/// without waking `rdx-dm-viewer`, the deferred move stalls until `MAX_WAIT_US` (50 ms) expires.
#[test]
fn send_input_wakes_the_idle_receive_thread_for_deferred_moves() {
    let (_host, viewer, rx) = presenting_pair();

    // Two back-to-back moves: the first leaves immediately, the second is deferred by 2 ms
    // (`POINTER_INTERVAL`) and relies on `rdx-dm-viewer` waking to fire `on_timer`.
    let sent_at = Instant::now();
    viewer
        .send_input(&rdxi::packet(rdxi::TYPE_MOVE, 0x11))
        .expect("first move");
    viewer
        .send_input(&rdxi::packet(rdxi::TYPE_MOVE, 0x22))
        .expect("deferred move");

    let mut second_at = None;
    let wait_end = Instant::now() + Duration::from_millis(200);
    while Instant::now() < wait_end {
        if let Ok((tag, at)) = rx.recv_timeout(Duration::from_millis(5)) {
            if tag == 0x22 {
                second_at = Some(at);
                break;
            }
        }
    }
    let elapsed = second_at
        .expect("deferred move arrived at host")
        .duration_since(sent_at);
    assert!(
        elapsed < Duration::from_millis(25),
        "deferred move stalled on idle receive thread: arrived in {elapsed:?} (expected < 25 ms)"
    );
}

/// `ViewerEndpoint::send_input()` must not acquire `Shared::engine` on the hot path: holding the engine
/// lock (simulating a long receive/reassembly critical section) must not block UI-thread input sealing or
/// transmission to the host.
#[test]
fn send_input_does_not_block_while_engine_lock_is_held() {
    let (_host, viewer, rx) = presenting_pair();

    // Hold `Shared::engine` continuously while sending input from the caller thread.
    let engine_guard = viewer.shared.lock();
    let started = Instant::now();
    viewer
        .send_input(&rdxi::packet(6, 0x77))
        .expect("send_input succeeds without engine lock");
    let pressure = viewer.input_lane_pressure();
    let call_elapsed = started.elapsed();

    assert_eq!(pressure.reliable_in_flight, 1);
    assert_eq!(pressure.reliable_waiting, 0);
    assert_eq!(pressure.outstanding_cap, INPUT_OUTSTANDING);

    let mut arrived = false;
    let wait_end = Instant::now() + Duration::from_millis(100);
    while Instant::now() < wait_end {
        if let Ok((tag, _)) = rx.recv_timeout(Duration::from_millis(5)) {
            if tag == 0x77 {
                arrived = true;
                break;
            }
        }
    }
    drop(engine_guard);

    assert!(
        call_elapsed < Duration::from_millis(10),
        "send_input blocked for {call_elapsed:?} while Shared::engine was held"
    );
    assert!(
        arrived,
        "input packet must reach the host while Shared::engine is held"
    );
}

/// Two-phase off-lock RS-FEC keeps `tracked()`, `bookkeeping()`, and `is_receiving_key_after()` accurate
/// while unlocked, reconstructs missing data shards in place on the pooled slab, and recycles the slab for
/// subsequent frames.
#[test]
fn off_lock_fec_preserves_tracking_and_reconstructs_on_pooled_slab() {
    const SHARD: usize = 1152;
    const K: usize = 6;
    const M: usize = 2;
    let frame_bytes = (K - 1) * SHARD + 237;

    let mut blob = vec![0u8; K * SHARD];
    let prefix = FramePrefix {
        capture_us: 100,
        encoded_us: 200,
        codec: VideoCodec::H264,
        key: true,
        layout_gen: 3,
    };
    blob[..PREFIX_LEN].copy_from_slice(&prefix.encode());
    for (i, byte) in blob[PREFIX_LEN..frame_bytes].iter_mut().enumerate() {
        *byte = ((i * 31 + 7) & 0xff) as u8;
    }
    let parity = encode_parity(&blob, K, M, SHARD);

    let mut reassembly = reassembly::Reassembly::new(SHARD, VideoCodec::H264);
    let mut output = reassembly::Output::default();
    let header_of = |frame_id: u32, index: usize| ShardHeader {
        frame_id,
        flags: if index >= K {
            FLAG_KEY | FLAG_PARITY
        } else {
            FLAG_KEY
        },
        discarded_before: 0,
        index: index as u16,
        k: K as u16,
        m: M as u16,
        frame_bytes: frame_bytes as u32,
        send_us: 1_000 + index as u32 * 50,
    };

    // Drop data shards 0 and 2; feed remaining 4 data shards and 2 parity shards.
    let mut pending = None;
    for index in [1, 3, 4, 5, 6, 7] {
        let shard = if index < K {
            &blob[index * SHARD..(index + 1) * SHARD]
        } else {
            &parity[(index - K) * SHARD..(index - K + 1) * SHARD]
        };
        let got = reassembly
            .on_shard_async(
                10_000 + index as i64 * 100,
                header_of(1, index),
                shard,
                &mut output,
            )
            .expect("shard accepted");
        if got.is_some() {
            pending = got;
        }
    }
    assert!(
        output.delivered.is_empty(),
        "delivery waits for off-lock FEC"
    );
    let mut pending = pending.expect("lossy completion yields PendingFec");

    // While unlocked in Slot::Reconstructing, tracking, memory accounting, and key detection stay exact.
    assert_eq!(reassembly.tracked(), (1, K * SHARD));
    assert_eq!(reassembly.bookkeeping().2, K * SHARD);
    assert!(reassembly.is_receiving_key_after(0));

    // Reconstruct off-lock and finish.
    let mut decoder = RsDecoder::new();
    assert!(pending.reconstruct(&mut decoder));
    let finished = reassembly.finish_reconstruct(12_000, pending, true);
    assert_eq!(finished.delivered.len(), 1);
    assert_eq!(reassembly.frames_recovered, 1);
    assert_eq!(finished.delivered[0].blob.as_slice(), &blob[..frame_bytes]);
    let first_ptr = finished.delivered[0].blob.as_ptr();
    drop(finished);

    // Next lossless frame acquires the recycled slab from SlabPool (same backing allocation, zero copy).
    let mut lossless_out = reassembly::Output::default();
    for index in 0..K {
        let got = reassembly
            .on_shard_async(
                20_000 + index as i64 * 100,
                header_of(2, index),
                &blob[index * SHARD..(index + 1) * SHARD],
                &mut lossless_out,
            )
            .expect("shard accepted");
        assert!(got.is_none(), "lossless fast path needs no PendingFec");
    }
    assert_eq!(lossless_out.delivered.len(), 1);
    assert_eq!(
        lossless_out.delivered[0].blob.as_slice(),
        &blob[..frame_bytes]
    );
    assert_eq!(
        lossless_out.delivered[0].blob.as_ptr(),
        first_ptr,
        "slab pool should recycle the previous frame's backing buffer"
    );
}

/// Security invariant & RFC 9331 host/viewer ECN lifecycle:
/// - Forged (bad AEAD) and replayed packets marked CE do NOT increment `ecn_ce`.
/// - Authenticated non-VIDEO packets (e.g. PONG) marked CE do NOT increment `ecn_ce`.
/// - Authenticated VIDEO packets marked ECT(1) / CE increment `ecn_ect1` / `ecn_ce` and echo in
///   FEEDBACK to the host.
/// - Host enables ECT(1) only AFTER validation (never on HELLO/CHALLENGE), and disables ECT(1)
///   automatically if `HOST_CONSENT_PAUSE` fires with zero feedback (blackhole protection).
#[test]
fn viewer_counts_ecn_only_after_aead_for_video_and_host_guards_blackhole() {
    use crate::addr::Interfaces;
    use crate::host::engine::{ControlOutcome, EngineConfig, HostEngine, Queued};
    use crate::host::VideoStep;
    use crate::net::Ecn;
    use crate::v2::{PathClass, PathEntry};
    use std::net::SocketAddr;

    struct AllAssigned;
    impl Interfaces for AllAssigned {
        fn is_assigned(&self, _: IpAddr) -> bool {
            true
        }
    }

    let host_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let viewer_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 50_123));
    let binding = [0x42u8; 32];

    let setup_pair = || {
        let mut host = HostEngine::standalone(
            EngineConfig {
                enabled: true,
                allow_loopback: true,
                encoders: CodecSet::H264_ONLY,
            },
            None,
        );
        host.set_binding(binding).unwrap();
        host.enable_ecn();
        host.set_paths(
            0,
            &[PathEntry {
                address: host_ip,
                class: PathClass::Wired,
            }],
        )
        .unwrap();
        let paths_msg = match host.pop() {
            Some(Queued::Action(HostAction::SendControl(msg))) => msg,
            other => panic!("expected DM_PATHS, got {other:?}"),
        };

        let mut viewer = ViewerEngine::standalone(false, true);
        viewer.enable_ecn();
        viewer.paths(0, &paths_msg, &[Some(host_ip)]).unwrap();
        let offer = viewer.offer_standalone(0, binding, DATAGRAM_LAN).unwrap();

        let pending = match host.control(100, &offer, &AllAssigned) {
            ControlOutcome::Bind(p) => p,
            ControlOutcome::Done => panic!("expected Bind"),
        };
        let serial = host.complete_offer(100, *pending, Some(49379)).unwrap();
        assert_eq!(host.out.ecn_mark, None, "no ECT(1) before validation");
        let answer = match host.pop() {
            Some(Queued::Action(HostAction::SendControl(msg))) => msg,
            other => panic!("expected DM_ANSWER, got {other:?}"),
        };
        viewer.control(200, &answer).unwrap();
        for probe in std::mem::take(&mut viewer.out.open) {
            viewer.probe_opened(200, probe.slot, true);
        }
        // HELLO -> CHALLENGE
        let probes = std::mem::take(&mut viewer.out.probes);
        assert!(!probes.is_empty());
        for (slot, mut pkt) in probes {
            host.on_datagram_on(
                300,
                300,
                serial,
                host_ip,
                viewer_addr,
                &mut pkt,
                &AllAssigned,
            );
            assert_eq!(host.out.ecn_mark, None, "no ECT(1) during HELLO/CHALLENGE");
            for mut reply in std::mem::take(&mut host.out.datagrams) {
                viewer.on_probe_datagram(400, 400, slot, &mut reply.bytes);
            }
        }
        // Complete path selection window -> CHALLENGE_ACK -> validation
        viewer.on_timer(400 + PATH_WINDOW + 1);
        let acks = std::mem::take(&mut viewer.out.datagrams);
        assert!(!acks.is_empty());
        let mut saw_ecn_enable = false;
        for mut pkt in acks {
            host.on_datagram_on(
                600,
                600,
                serial,
                host_ip,
                viewer_addr,
                &mut pkt,
                &AllAssigned,
            );
            if host.out.ecn_mark.take() == Some((serial, Some(host_ip), true)) {
                saw_ecn_enable = true;
            }
        }
        assert!(saw_ecn_enable, "host must enable ECT(1) on validation");
        (host, viewer, serial)
    };

    // Part A: AEAD-before-ECN + VIDEO-only counting + FEEDBACK echo to host.
    let (mut host, mut viewer, serial) = setup_pair();
    // Feed any PONG back to viewer marked CE: must NOT increment ecn_ce.
    let pongs = std::mem::take(&mut host.out.datagrams);
    assert!(!pongs.is_empty(), "PING after validation produces a PONG");
    for mut pkt in pongs {
        viewer.on_datagram_async(700, 700, &mut pkt.bytes, Ecn::Ce);
    }
    assert_eq!(viewer.counters.ecn_ce, 0, "PONG with CE must not count");
    assert_eq!(viewer.counters.ecn_ect1, 0);

    // Submit a 2-shard key frame on host and collect its VIDEO datagrams.
    let frame = EncodedFrame {
        data: vec![0xaa; 2000],
        codec: VideoCodec::H264,
        key: true,
        recovery: false,
        capture_us: 800,
        encoded_us: 900,
        width: 1280,
        height: 720,
    };
    assert!(host.submit_now(1_000, &frame, 0));
    let mut video_pkts = Vec::new();
    let mut t = 1_000i64;
    while let VideoStep::Packet(out) = host.next_video(t, serial) {
        video_pkts.push(out.bytes);
        t += 10;
    }
    assert!(video_pkts.len() >= 2, "need at least 2 video shards");

    // 1. Forged CE packet (corrupted AEAD tag): rejected, ecn_ce stays 0!
    let mut forged = video_pkts[0].clone();
    let last = forged.len() - 1;
    forged[last] ^= 0xff;
    let rejected_before = viewer.counters.packets_rejected;
    viewer.on_datagram_async(2_000, 2_000, &mut forged, Ecn::Ce);
    assert_eq!(viewer.counters.packets_rejected, rejected_before + 1);
    assert_eq!(
        viewer.counters.ecn_ce, 0,
        "forged CE must not increment ecn_ce"
    );
    assert_eq!(viewer.counters.ecn_ect1, 0);

    // 2. Genuine shard 0 with Ecn::Ect1, then replay it with Ecn::Ce.
    let mut shard0 = video_pkts[0].clone();
    let mut replay0 = video_pkts[0].clone();
    viewer.on_datagram_async(2_100, 2_100, &mut shard0, Ecn::Ect1);
    assert_eq!(viewer.counters.ecn_ect1, 1);
    assert_eq!(viewer.counters.ecn_ce, 0);
    viewer.on_datagram_async(2_110, 2_110, &mut replay0, Ecn::Ce);
    assert_eq!(
        viewer.counters.ecn_ce, 0,
        "replayed CE must not increment ecn_ce"
    );

    // 3. Genuine remaining shards with Ecn::Ce -> frame 1 completes (plus trailing FEC shards).
    for (idx, pkt) in video_pkts.iter().enumerate().skip(1) {
        let mut copy = pkt.clone();
        let at = 2_200 + idx as i64 * 10;
        viewer.on_datagram_async(at, at, &mut copy, Ecn::Ce);
    }
    let expected_ce = (video_pkts.len() - 1) as u64;
    assert_eq!(viewer.counters.ecn_ect1, 1);
    assert_eq!(viewer.counters.ecn_ce, expected_ce);

    // 4. Send a small second frame (Ecn::Ect1) so its completion emits FEEDBACK carrying all
    // cumulative ECN counts (including frame 1's trailing FEC shards).
    let frame2 = EncodedFrame {
        data: vec![0x66u8; 200],
        codec: VideoCodec::H264,
        key: false,
        recovery: false,
        capture_us: 100_000,
        encoded_us: 100_100,
        width: 1280,
        height: 720,
    };
    assert!(host.submit_now(100_200, &frame2, 0));
    let mut t2 = 100_200i64;
    let mut frame2_pkts = Vec::new();
    while let VideoStep::Packet(out) = host.next_video(t2, serial) {
        frame2_pkts.push(out.bytes);
        t2 += 10;
    }
    assert!(!frame2_pkts.is_empty());
    let mut expected_ect1 = 1u64;
    for (idx, pkt) in frame2_pkts.iter().enumerate() {
        let mut copy = pkt.clone();
        let at = 100_500 + idx as i64 * 10;
        viewer.on_datagram_async(at, at, &mut copy, Ecn::Ect1);
        expected_ect1 += 1;
    }
    assert_eq!(viewer.counters.ecn_ect1, expected_ect1);
    assert_eq!(viewer.counters.ecn_ce, expected_ce);

    // Deliver viewer's FEEDBACK packets to host and confirm host sees the echoed ECN counts & reacts!
    let mut feedback_count = 0;
    let mut deliver_t = 105_000i64;
    for mut pkt in std::mem::take(&mut viewer.out.datagrams) {
        if pkt.get(1) == Some(&crate::wire::FEEDBACK) {
            feedback_count += 1;
        }
        host.on_datagram_on(
            deliver_t,
            deliver_t,
            serial,
            host_ip,
            viewer_addr,
            &mut pkt,
            &AllAssigned,
        );
        deliver_t += 100;
    }
    assert!(
        feedback_count >= 2,
        "viewer emitted FEEDBACK for both frames"
    );
    let hstats = host.stats(deliver_t);
    assert!(hstats.ecn_ect1 >= 2, "host observed echoed ECT(1) shards");
    assert_eq!(hstats.ecn_ce, expected_ce);
    assert!(hstats.ecn_decreases >= 1);

    // Part B: Host blackhole protection — consent pause with zero feedback disables ECT(1).
    let (mut host_bh, _viewer_bh, serial_bh) = setup_pair();
    host_bh.out.ecn_mark = None;
    host_bh.on_timer(600 + HOST_CONSENT_PAUSE + 1);
    assert_eq!(
        host_bh.out.ecn_mark,
        Some((serial_bh, Some(host_ip), false)),
        "HOST_CONSENT_PAUSE with zero feedback must disable ECT(1)"
    );
}

/// A genuine non-CHALLENGE packet arriving on a spare probe socket must be ignored before
/// `open_packet` runs so it cannot advance or poison `session.replay` and cause the real
/// media datagram to be dropped as a replay.
#[test]
fn probe_socket_non_challenge_packet_does_not_poison_replay_window() {
    use crate::addr::Interfaces;
    use crate::host::engine::{ControlOutcome, EngineConfig, HostEngine, Queued};
    use crate::host::VideoStep;
    use crate::v2::{PathClass, PathEntry};
    use std::net::SocketAddr;

    struct AllAssigned;
    impl Interfaces for AllAssigned {
        fn is_assigned(&self, _: IpAddr) -> bool {
            true
        }
    }

    let host_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let viewer_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 50_124));
    let binding = [0x43u8; 32];

    let mut host = HostEngine::standalone(
        EngineConfig {
            enabled: true,
            allow_loopback: true,
            encoders: CodecSet::H264_ONLY,
        },
        None,
    );
    host.set_binding(binding).unwrap();
    host.set_paths(
        0,
        &[PathEntry {
            address: host_ip,
            class: PathClass::Wired,
        }],
    )
    .unwrap();
    let paths_msg = match host.pop() {
        Some(Queued::Action(HostAction::SendControl(msg))) => msg,
        other => panic!("expected DM_PATHS, got {other:?}"),
    };

    let mut viewer = ViewerEngine::standalone(false, true);
    viewer.paths(0, &paths_msg, &[Some(host_ip)]).unwrap();
    let offer = viewer.offer_standalone(0, binding, DATAGRAM_LAN).unwrap();

    let pending = match host.control(100, &offer, &AllAssigned) {
        ControlOutcome::Bind(p) => p,
        ControlOutcome::Done => panic!("expected Bind"),
    };
    let serial = host.complete_offer(100, *pending, Some(49380)).unwrap();
    let answer = match host.pop() {
        Some(Queued::Action(HostAction::SendControl(msg))) => msg,
        other => panic!("expected DM_ANSWER, got {other:?}"),
    };
    viewer.control(200, &answer).unwrap();
    for probe in std::mem::take(&mut viewer.out.open) {
        viewer.probe_opened(200, probe.slot, true);
    }
    for (slot, mut pkt) in std::mem::take(&mut viewer.out.probes) {
        host.on_datagram_on(
            300,
            300,
            serial,
            host_ip,
            viewer_addr,
            &mut pkt,
            &AllAssigned,
        );
        for mut reply in std::mem::take(&mut host.out.datagrams) {
            viewer.on_probe_datagram(400, 400, slot, &mut reply.bytes);
        }
    }
    viewer.on_timer(400 + PATH_WINDOW + 1);
    for mut pkt in std::mem::take(&mut viewer.out.datagrams) {
        host.on_datagram_on(
            600,
            600,
            serial,
            host_ip,
            viewer_addr,
            &mut pkt,
            &AllAssigned,
        );
    }

    let frame = EncodedFrame {
        data: vec![0xab; 400],
        codec: VideoCodec::H264,
        key: true,
        recovery: false,
        capture_us: 800,
        encoded_us: 900,
        width: 1280,
        height: 720,
    };
    assert!(host.submit_now(1_000, &frame, 0));
    let video_pkt = match host.next_video(1_000, serial) {
        VideoStep::Packet(out) => out.bytes,
        other => panic!("expected VIDEO packet, got {other:?}"),
    };
    assert_eq!(video_pkt.get(1).copied(), Some(crate::wire::VIDEO));

    let received_before = viewer.counters.packets_received;
    let rejected_before = viewer.counters.packets_rejected;

    // Deliver a copy of the genuine VIDEO packet to a non-chosen probe slot first.
    let mut probe_copy = video_pkt.clone();
    viewer.on_probe_datagram(2_000, 2_000, 16, &mut probe_copy);
    assert_eq!(viewer.counters.packets_received, received_before);
    assert_eq!(viewer.counters.packets_rejected, rejected_before);

    // Delivering the real VIDEO packet on the active path must still succeed (not be dropped as replay).
    let mut active_copy = video_pkt;
    viewer.on_datagram(2_010, 2_010, &mut active_copy);
    assert_eq!(viewer.counters.packets_received, received_before + 1);
    assert_eq!(viewer.counters.packets_rejected, rejected_before);
}

#[test]
fn send_mic_audio_never_locks_viewer_engine() {
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let binding = [0xc4; 32];
    let mut host = HostController::new_for(
        crate::DmVersion::V2,
        HostConfig {
            enabled: true,
            preferred_port: 0,
            ephemeral_fallback: true,
            wake: Arc::new(|| {}),
            admission: Arc::new(|| {}),
            input: None,
            encoders: CodecSet::H264_ONLY,
        },
    )
    .expect("v2 host");
    host.set_allow_loopback(true);
    host.set_binding(binding).expect("binding");
    host.set_takes_mic(true);
    let mut mic_rx = host.take_mic_receiver().expect("mic receiver");
    host.set_paths(&[crate::PathEntry {
        class: crate::PathClass::Tailscale,
        address: loopback,
    }])
    .expect("paths");

    let viewer = ViewerEndpoint::new_for(
        crate::DmVersion::V2,
        ALLOW_LOOPBACK,
        Box::new(|_| {}),
        Box::new(|_, _| {}),
    )
    .expect("v2 viewer");
    let offer = viewer
        .offer_standalone(binding, DATAGRAM_LAN)
        .expect("offer");
    host.control(&offer);

    let deadline = Instant::now() + Duration::from_secs(5);
    let sender = viewer.mic_sender();
    while Instant::now() < deadline && !sender.is_ready() {
        while let Some(action) = host.poll() {
            if let HostAction::SendControl(bytes) = action {
                if crate::is_dm_paths(&bytes) {
                    viewer.paths(&bytes, &[Some(loopback)]).expect("paths");
                } else {
                    let _ = viewer.control(&bytes);
                }
            }
        }
        while let Some(msg) = viewer.take_control() {
            host.control(&msg);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(sender.is_ready(), "v2 viewer main socket must become ready");

    // Holding `Shared::engine` on the calling thread proves `send_mic_audio` never locks it
    // (acquiring a non-reentrant Mutex on the same thread would deadlock).
    let engine_guard = viewer.shared.lock();
    let payload = [0x6du8; 80];
    sender
        .send_mic_audio(&payload)
        .expect("send_mic_audio succeeds while Shared::engine is locked");
    let wait_end = Instant::now() + Duration::from_secs(2);
    let mut arrived = None;
    while Instant::now() < wait_end {
        if let Some(pkt) = mic_rx.pop() {
            arrived = Some(pkt);
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    drop(engine_guard);

    let pkt = arrived.expect("MIC_AUDIO must reach host while Shared::engine is locked");
    assert_eq!(pkt.as_bytes(), &payload);
}
