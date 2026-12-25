//! End-to-end integration test for native viewer bilateral Direct UDP P2P through the public
//! `GuestSession` facade against a real `rdx_guest_link::Splice` and `GuestService`:
//!
//! 1. Default off and single-side consent stay `GuestRoute::Relayed` and deliver frames over relay.
//! 2. Enabling bilateral consent on both host and viewer upgrades seamlessly to `GuestRoute::Direct`
//!    and delivers live H.264 video frames over encrypted Direct UDP datagrams.
//! 3. Calling `session.set_direct_p2p(false)` immediately reverts to `GuestRoute::Relayed` and
//!    continues delivering live frames without disconnecting.

use std::{
    ffi::c_void,
    net::SocketAddr,
    sync::{mpsc as std_mpsc, Arc, Mutex},
    time::{Duration, SystemTime},
};

use ed25519_dalek::SigningKey;
use rdx_guest::{Codec, Control, Picture, Pointer, VideoCodec};
use rdx_guest_link::{
    sign, system_clock, DesktopFault, FrameWake, GuestService, Latched, LinkEvent, LinkEventKind,
    MintRequest, Minted, ServiceConfig, SharedDesktop, Splice, VideoFault, VideoFrame, VideoPoll,
    VideoRate, VideoSource,
};
use rdx_viewer_core::facade::{
    GuestEvents, GuestP2pStatus, GuestPicture, GuestRoute, GuestSession, GuestState, QualityStatus,
};
use rdx_viewer_core::frame_sink::{
    now_us, rdx_viewer_session_attach_frame_sink, rdx_viewer_session_detach_frame_sink,
    rdx_viewer_session_release_presenter_port, RdxFrame, RdxFrameReports, RdxFrameSink,
    RdxViewerSession, RDX_FRAME_CODEC_H264,
};
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(10);
const SIDE: u16 = 64;
const H264_BIT: u32 = 1 << (RDX_FRAME_CODEC_H264 - 1);

#[derive(Default)]
struct ScreenState {
    colour: [u8; 3],
    count: u64,
    wake: Option<FrameWake>,
    output_wake: Option<FrameWake>,
    pending: Option<VideoPoll>,
    encoded: u32,
}

#[derive(Clone, Default)]
struct Screen(Arc<Mutex<ScreenState>>);

impl Screen {
    fn show(&self, colour: [u8; 3]) {
        let wake = {
            let mut screen = self.0.lock().unwrap();
            screen.colour = colour;
            screen.count += 1;
            screen.wake.clone()
        };
        if let Some(wake) = wake {
            wake.frame();
        }
    }
}

struct Desktop {
    screen: Screen,
    given: u64,
}

struct Painter {
    screen: Screen,
    seen: u64,
}

impl SharedDesktop for Desktop {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        Ok(())
    }

    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        let screen = self.screen.0.lock().unwrap();
        let is_new = screen.count > self.given;
        self.given = screen.count;
        let [r, g, b] = screen.colour;
        Ok(is_new.then(|| Picture {
            width: SIDE,
            height: SIDE,
            rgba: [r, g, b, 0xff].repeat(usize::from(SIDE) * usize::from(SIDE)),
        }))
    }

    fn point(&mut self, _: Pointer, _: (u16, u16)) -> Result<(), DesktopFault> {
        Ok(())
    }

    fn end(&mut self) {}

    fn video(&mut self) -> Option<Box<dyn VideoSource>> {
        Some(Box::new(Painter {
            screen: self.screen.clone(),
            seen: 0,
        }))
    }

    fn watch(&mut self, wake: FrameWake) {
        self.screen.0.lock().unwrap().wake = Some(wake);
    }
}

impl VideoSource for Painter {
    fn codecs(&self) -> u8 {
        Codec::H264.bit()
    }

    fn latch(&mut self) -> Result<Option<Latched>, VideoFault> {
        let screen = self.screen.0.lock().unwrap();
        let is_new = screen.count > self.seen;
        self.seen = screen.count;
        Ok((screen.count > 0).then_some(Latched {
            width: SIDE,
            height: SIDE,
            is_new,
        }))
    }

    fn submit(&mut self, _: (u16, u16), _: VideoCodec, key: bool) -> Result<(), VideoFault> {
        let wake = {
            let mut screen = self.screen.0.lock().unwrap();
            let mut annex_b = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
            annex_b.extend_from_slice(&screen.colour);
            screen.encoded += 1;
            annex_b.extend_from_slice(&screen.encoded.to_be_bytes());
            screen.pending = Some(VideoPoll::Frame(VideoFrame { key, annex_b }));
            screen.output_wake.clone()
        };
        if let Some(wake) = wake {
            wake.frame();
        }
        Ok(())
    }

    fn poll(&mut self) -> VideoPoll {
        self.screen
            .0
            .lock()
            .unwrap()
            .pending
            .take()
            .unwrap_or(VideoPoll::Pending)
    }

    fn watch_output(&mut self, wake: FrameWake) {
        self.screen.0.lock().unwrap().output_wake = Some(wake);
    }

    fn set_rate(&mut self, _: VideoRate) {}
}

fn forward<T: Send + 'static>(from: std_mpsc::Receiver<T>) -> mpsc::UnboundedReceiver<T> {
    let (to, received) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for item in from {
            if to.send(item).is_err() {
                break;
            }
        }
    });
    received
}

fn plan_key() -> SigningKey {
    SigningKey::from_bytes(&[0x33; 32])
}

fn plan() -> Vec<u8> {
    sign(
        SystemTime::now() + Duration::from_secs(7200),
        &[9; 16],
        &plan_key(),
    )
    .expect("sign")
}

struct Host {
    splice: Splice,
    service: GuestService,
    events: mpsc::UnboundedReceiver<LinkEvent>,
    screen: Screen,
}

impl Host {
    async fn start() -> Self {
        let splice = Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None)
            .await
            .expect("bind splice");
        let screen = Screen::default();
        let desktop = Desktop {
            screen: screen.clone(),
            given: 0,
        };
        let config = ServiceConfig {
            plan_key: plan_key().verifying_key(),
            clock: system_clock(),
            owner_session: Arc::new(|| false),
            host_name: "p2p-host".into(),
        };
        let (service, events) = GuestService::start(config, Box::new(desktop)).expect("start");
        Self {
            splice,
            service,
            events: forward(events),
            screen,
        }
    }

    fn mint(&self) -> Minted {
        let addr = self.splice.local_addr();
        self.service
            .mint(&MintRequest {
                splice: &format!("ws://{addr}"),
                page: &format!("http://{addr}"),
                plan: &plan(),
                seconds: 3600,
                control: Control::Input,
                sound: false,
                mic: false,
                billing: None,
            })
            .expect("mint")
    }

    async fn waiting(&mut self) {
        loop {
            let event = tokio::time::timeout(WAIT, self.events.recv())
                .await
                .expect("waiting event in time")
                .expect("event stream open");
            if event.kind == LinkEventKind::Waiting {
                return;
            }
        }
    }
}

struct Shell {
    states: mpsc::UnboundedSender<GuestState>,
}

impl GuestEvents for Shell {
    fn on_guest_state(&self, state: GuestState) {
        let _ = self.states.send(state);
    }

    fn on_guest_picture(&self, _: GuestPicture) {}

    fn on_guest_quality(&self, _: QualityStatus) {}
}

type PresentedFn = unsafe extern "C" fn(*mut c_void, u32, i64, i64);

struct PresenterState {
    frames: mpsc::UnboundedSender<u32>,
    presented: Mutex<Option<(PresentedFn, *mut c_void)>>,
}

// SAFETY: `presented` only holds a C function pointer and a context pointer owned by `Video` while
// attached; the test detaches before dropping the presenter.
unsafe impl Send for PresenterState {}
unsafe impl Sync for PresenterState {}

unsafe extern "C" fn sink_attached(sink: *mut c_void, reports: *const RdxFrameReports) {
    let state = unsafe { &*sink.cast::<PresenterState>() };
    let reports = unsafe { &*reports };
    *state.presented.lock().unwrap() = reports.presented.map(|f| (f, reports.context));
}

unsafe extern "C" fn sink_frame(sink: *mut c_void, frame: *const RdxFrame) {
    let state = unsafe { &*sink.cast::<PresenterState>() };
    let frame_id = unsafe { (*frame).frame_id };
    let report = *state.presented.lock().unwrap();
    if let Some((presented, context)) = report {
        let ts = now_us();
        unsafe { presented(context, frame_id, ts, 0) };
    }
    let _ = state.frames.send(frame_id);
}

struct Presenter {
    _state: Box<PresenterState>,
    frames: mpsc::UnboundedReceiver<u32>,
    handle: *mut RdxViewerSession,
}

impl Presenter {
    fn attach(session: &Arc<GuestSession>) -> Self {
        let (tx, frames) = mpsc::unbounded_channel();
        let state = Box::new(PresenterState {
            frames: tx,
            presented: Mutex::new(None),
        });
        let sink = RdxFrameSink {
            struct_size: size_of::<RdxFrameSink>() as u32,
            sink: std::ptr::from_ref(state.as_ref()).cast_mut().cast(),
            frame: Some(sink_frame),
            sample: None,
            attached: Some(sink_attached),
            attempt_began: None,
            attempt_presenting: None,
            attempt_ended: None,
            set_filter: None,
            decoders: H264_BIT,
        };
        let handle = session.presenter_port() as usize as *mut RdxViewerSession;
        // SAFETY: valid presenter port from `session` and pinned `state` kept until detach.
        let refused = unsafe { rdx_viewer_session_attach_frame_sink(handle, &sink) };
        assert_eq!(refused, 0, "guest session accepts presenter");
        Self {
            _state: state,
            frames,
            handle,
        }
    }

    async fn next_frame(&mut self) -> u32 {
        tokio::time::timeout(WAIT, self.frames.recv())
            .await
            .expect("video frame in time")
            .expect("presenter channel open")
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        // SAFETY: matching handle attached in `attach`.
        unsafe {
            rdx_viewer_session_detach_frame_sink(self.handle);
            rdx_viewer_session_release_presenter_port(self.handle);
        }
    }
}

/// End-to-end bilateral Direct UDP P2P through `GuestSession`:
/// 1. Default off & single-side consent stay `Relayed` and deliver frames over the relay.
/// 2. Enabling bilateral consent on both host and viewer upgrades to `Direct` and delivers frames
///    over Direct UDP datagrams.
/// 3. Calling `session.set_direct_p2p(false)` immediately reverts to `Relayed` and keeps
///    delivering frames without disconnecting.
#[tokio::test]
async fn guest_session_direct_p2p_bilateral_upgrade_and_one_click_revert() {
    let mut host = Host::start().await;
    let minted = host.mint();
    host.waiting().await;

    let (states_tx, mut states) = mpsc::unbounded_channel();
    let session = GuestSession::open(
        minted.url.as_str().to_owned(),
        Arc::new(Shell { states: states_tx }),
    )
    .expect("open guest session");
    let mut presenter = Presenter::attach(&session);

    // Wait for Connected.
    loop {
        let state = tokio::time::timeout(WAIT, states.recv())
            .await
            .expect("state in time")
            .expect("state stream open");
        if matches!(state, GuestState::Connected { .. }) {
            break;
        }
    }
    assert!(
        session.host_supports_direct_p2p(),
        "real GuestService advertises HOST_CAP_DIRECT_P2P"
    );
    assert_eq!(session.route(), GuestRoute::Relayed);
    assert_eq!(session.p2p_status(), GuestP2pStatus::Off);

    // 1a. Default off: delivers relayed video frames cleanly.
    host.screen.show([10, 20, 30]);
    let frame1 = presenter.next_frame().await;
    assert_eq!(session.route(), GuestRoute::Relayed);

    // 1b. Single-side consent (viewer allows, host explicitly reported off): stays Relayed (HostOff).
    session.set_direct_p2p(true);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while tokio::time::Instant::now() < deadline {
        if session.p2p_status() == GuestP2pStatus::HostOff {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(session.route(), GuestRoute::Relayed);
    assert_eq!(session.p2p_status(), GuestP2pStatus::HostOff);
    host.screen.show([40, 50, 60]);
    let frame2 = presenter.next_frame().await;
    assert!(
        frame2 > frame1,
        "relayed frames continue under single-side consent"
    );
    assert_eq!(session.route(), GuestRoute::Relayed);

    // 2. Bilateral consent: enable host too -> upgrades to GuestRoute::Direct and delivers live
    //    H.264 frames over Direct UDP datagrams!
    host.service.set_direct_p2p(true);
    let mut colour = 70u8;
    let upgrade_deadline = tokio::time::Instant::now() + WAIT;
    while session.route() != GuestRoute::Direct {
        assert!(
            tokio::time::Instant::now() < upgrade_deadline,
            "timed out waiting for GuestRoute::Direct (route={:?}, status={:?})",
            session.route(),
            session.p2p_status()
        );
        colour = colour.wrapping_add(1);
        host.screen.show([colour, 100, 150]);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(session.route(), GuestRoute::Direct);
    assert_eq!(session.p2p_status(), GuestP2pStatus::Direct);

    // Drain any queued frames and verify fresh live video frames arrive while on Direct UDP.
    let mut latest = frame2;
    while let Ok(id) = presenter.frames.try_recv() {
        latest = latest.max(id);
    }
    colour = colour.wrapping_add(1);
    host.screen.show([colour, 200, 210]);
    let direct_frame = loop {
        let id = presenter.next_frame().await;
        if id > latest {
            break id;
        }
    };
    assert!(direct_frame > latest);
    assert_eq!(session.route(), GuestRoute::Direct);

    // 3. 1-click viewer revert: set_direct_p2p(false) immediately reverts to GuestRoute::Relayed
    //    and continues delivering video frames without disconnecting!
    session.set_direct_p2p(false);
    let revert_deadline = tokio::time::Instant::now() + WAIT;
    while session.route() != GuestRoute::Relayed {
        assert!(
            tokio::time::Instant::now() < revert_deadline,
            "timed out waiting for revert to Relayed (route={:?}, status={:?})",
            session.route(),
            session.p2p_status()
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(session.route(), GuestRoute::Relayed);
    assert_eq!(session.p2p_status(), GuestP2pStatus::WaitingForGuest);

    // Confirm session did NOT end and live video frames continue flowing over Relayed stream.
    let mut post_revert_base = direct_frame;
    while let Ok(id) = presenter.frames.try_recv() {
        post_revert_base = post_revert_base.max(id);
    }
    colour = colour.wrapping_add(1);
    host.screen.show([220, colour, 40]);
    let relayed_frame_after_revert = loop {
        let id = presenter.next_frame().await;
        if id > post_revert_base {
            break id;
        }
    };
    assert!(relayed_frame_after_revert > post_revert_base);
    assert_eq!(session.route(), GuestRoute::Relayed);
    while let Ok(state) = states.try_recv() {
        assert!(
            !matches!(state, GuestState::Ended { .. } | GuestState::Reconnecting),
            "session must not drop or reconnect on 1-click revert: {state:?}"
        );
    }

    drop(presenter);
    session.disconnect();
    host.service.stop();
    host.splice.close().await;
}
