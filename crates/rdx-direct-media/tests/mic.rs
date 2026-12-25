//! End-to-end loopback tests for Direct v2 viewer-to-host MIC_AUDIO (0x31).

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdx_direct_media::host::{HostAction, HostConfig, HostController};
use rdx_direct_media::v2::{MIC_AUDIO_BODY_MAX_LEN, MIC_AUDIO_BODY_MIN_LEN};
use rdx_direct_media::viewer::{MicSendError, ViewerEndpoint, ALLOW_LOOPBACK};
use rdx_direct_media::{is_dm_paths, DmVersion, PathClass, PathEntry};

const BINDING: [u8; 32] = [0xd5; 32];
const PATIENCE: Duration = Duration::from_secs(5);

fn loopback() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn bring_up_v2_pair() -> (HostController, ViewerEndpoint) {
    let mut host = HostController::new_for(
        DmVersion::V2,
        HostConfig {
            enabled: true,
            preferred_port: 0,
            ephemeral_fallback: true,
            wake: Arc::new(|| {}),
            admission: Arc::new(|| {}),
            input: None,
            encoders: rdx_direct_media::CodecSet::H264_ONLY,
        },
    )
    .expect("v2 host");
    host.set_allow_loopback(true);
    host.set_binding(BINDING).expect("binding");
    host.set_paths(&[PathEntry {
        class: PathClass::Tailscale,
        address: loopback(),
    }])
    .expect("paths");

    let viewer = ViewerEndpoint::new_for(
        DmVersion::V2,
        ALLOW_LOOPBACK,
        Box::new(|_| {}),
        Box::new(|_, _| {}),
    )
    .expect("v2 viewer");
    let offer = viewer.offer_standalone(BINDING, 1400).expect("offer");
    host.control(&offer);

    let deadline = Instant::now() + PATIENCE;
    while Instant::now() < deadline {
        while let Some(action) = host.poll() {
            if let HostAction::SendControl(bytes) = action {
                if is_dm_paths(&bytes) {
                    viewer.paths(&bytes, &[Some(loopback())]).expect("paths");
                } else {
                    let _ = viewer.control(&bytes);
                }
            }
        }
        while let Some(msg) = viewer.take_control() {
            host.control(&msg);
        }
        if host.stats().validated >= 1 && viewer.mic_sender().is_ready() {
            return (host, viewer);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("Direct v2 loopback pair did not validate in time");
}

#[test]
fn mic_audio_round_trip_and_takes_mic_pre_aead_gating() {
    let (mut host, viewer) = bring_up_v2_pair();
    let mut mic_rx = host.take_mic_receiver().expect("first take succeeds");
    assert!(
        host.take_mic_receiver().is_none(),
        "second take returns None"
    );

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_clone = Arc::clone(&wakes);
    host.set_mic_wake(Some(Arc::new(move || {
        wakes_clone.fetch_add(1, Ordering::AcqRel);
    })));

    // 1. Malformed bodies are rejected on the viewer without touching the network.
    assert_eq!(
        viewer.send_mic_audio(&[0u8; MIC_AUDIO_BODY_MIN_LEN - 1]),
        Err(MicSendError::Malformed)
    );
    assert_eq!(
        viewer.send_mic_audio(&[0u8; MIC_AUDIO_BODY_MAX_LEN + 1]),
        Err(MicSendError::Malformed)
    );

    // 2. Default takes_mic == false: host drops 0x31 pre-AEAD and delivers nothing.
    assert!(!host.takes_mic());
    let rejected_before = host.stats().packets_rejected;
    let body_a = [0x41u8; 96];
    viewer.send_mic_audio(&body_a).expect("viewer sends");
    let deadline = Instant::now() + PATIENCE;
    while Instant::now() < deadline && host.stats().packets_rejected == rejected_before {
        let _ = host.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        host.stats().packets_rejected > rejected_before,
        "0x31 must be rejected pre-AEAD while takes_mic is false"
    );
    assert!(mic_rx.pop().is_none());
    assert_eq!(wakes.load(Ordering::Acquire), 0);

    // 3. Enable takes_mic: viewer MIC_AUDIO round-trips intact into MicReceiver and fires wake.
    host.set_takes_mic(true);
    assert!(host.takes_mic());
    let mut body_b = vec![0u8; 101];
    for (i, byte) in body_b.iter_mut().enumerate() {
        *byte = (i as u8).wrapping_mul(7).wrapping_add(3);
    }
    viewer
        .mic_sender()
        .send_mic_audio(&body_b)
        .expect("mic_sender sends");

    let deadline = Instant::now() + PATIENCE;
    let mut received = None;
    while Instant::now() < deadline {
        let _ = host.poll();
        if let Some(pkt) = mic_rx.pop() {
            received = Some(pkt);
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let pkt = received.expect("MIC_AUDIO packet delivered after set_takes_mic(true)");
    assert_eq!(pkt.as_bytes(), body_b.as_slice());
    assert!(wakes.load(Ordering::Acquire) >= 1);
    assert_eq!(host.stats().mic_packets_received, 1);

    // 4. Disable takes_mic mid-session: subsequent 0x31 is rejected pre-AEAD again.
    host.set_takes_mic(false);
    let rejected_mid = host.stats().packets_rejected;
    viewer.send_mic_audio(&[0x55u8; 96]).expect("viewer sends");
    let deadline = Instant::now() + PATIENCE;
    while Instant::now() < deadline && host.stats().packets_rejected == rejected_mid {
        let _ = host.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(host.stats().packets_rejected > rejected_mid);
    assert!(mic_rx.pop().is_none());
}

#[test]
fn v1_endpoints_refuse_mic_audio() {
    let viewer = ViewerEndpoint::new(ALLOW_LOOPBACK, Box::new(|_| {}), Box::new(|_, _| {}))
        .expect("v1 viewer");
    assert_eq!(
        viewer.send_mic_audio(&[0u8; 64]),
        Err(MicSendError::Unsupported)
    );
    assert!(!viewer.mic_sender().is_ready());

    let mut host = HostController::new(HostConfig {
        enabled: true,
        preferred_port: 0,
        ephemeral_fallback: true,
        wake: Arc::new(|| {}),
        admission: Arc::new(|| {}),
        input: None,
        encoders: rdx_direct_media::CodecSet::H264_ONLY,
    });
    host.set_takes_mic(true);
    assert!(!host.takes_mic(), "v1 host ignores set_takes_mic(true)");
}
