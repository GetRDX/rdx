//! The core against a host end in process, through the facade and the C frame interface.
//!
//! Nothing here stands in for the pieces the core drives. The host end is the session
//! crate's own LAN host on a pairing store of its own, admitting over real TLS on loopback,
//! and `rdx_direct_media::HostController` with the host's input `Controller` behind its
//! lane, held by the calling rules a host's session loop keeps. The viewer end pairs once
//! with the host's code and then joins through the facade, as a shell does, with a
//! presenter attached through the exported C functions.
//!
//! Loopback stands for the host's addresses, which a harness may list and the facade may
//! not: the sessions here are started with the crate's own switch for it.

mod admitted;
mod app_window;
mod audio;
mod codec;
#[cfg(feature = "development")]
mod development;
mod displays;
// The home window's list is a desktop's: these tests run on macOS and Linux.
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod directory;
mod host;
mod lan_pairing;
mod lan_target;
mod mic;
mod presence;
mod quality;
mod session;
mod stats;
mod stills;
mod store;

use crate::audio_port::{rdx_viewer_audio_render, rdx_viewer_session_release_audio_port};
use crate::connect::Asking;
use crate::facade::*;
use crate::frame_sink::{
    rdx_viewer_session_attach_frame_sink, rdx_viewer_session_detach_frame_sink,
    rdx_viewer_session_release_presenter_port, release_session, retain_session, RdxFrame,
    RdxFrameReports, RdxFrameSink, RdxViewerSession,
};
use host::{Command, Host, HostOptions};
use rdx_input::viewport::Viewport;
use rdx_input::{Action, PhysicalKey};
use rdx_session::lan::{ExperimentalLanHelper, ExperimentalStoreChannel, PairingCode};
use rdx_session::{Answer, Asked, Changes, LocalTailscale, NoAnswer, NodeId, PeerPath, Peers};
use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The code the host's invitation is opened with and the viewer pairs by.
const CODE: &[u8; 8] = b"ABCD2345";
const PATIENCE: Duration = Duration::from_secs(20);

/// A process owns four pairing stores at a time and runs two password computations at a
/// time, and turns away what is beyond either as busy. A test with a host owns two or three
/// stores, so those tests take turns: the host holds the turn for as long as it lives.
pub(super) static TURN: Mutex<()> = Mutex::new(());
static ROOTS: AtomicU32 = AtomicU32::new(0);

/// A private directory for one pairing store, removed with the test.
pub(super) struct Root(pub PathBuf);

impl Root {
    pub(super) fn new(label: &str) -> Self {
        let shared = if cfg!(target_os = "macos") {
            "/private/tmp"
        } else {
            "/tmp"
        };
        // The store takes only some file systems, and a machine's shared temporary
        // directory may be on another: a run can name its scratch directory, as it does
        // for the session crate's own store tests.
        let parent = std::env::var_os("RDX_LAN_TEST_ROOT")
            .map_or_else(|| PathBuf::from(shared), PathBuf::from);
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = parent.join(format!(
            "rdx-viewer-core-{label}-{}-{unique}-{}",
            std::process::id(),
            ROOTS.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        // This process's holder keeps a store for five seconds after its last use, and a
        // process owns four stores at a time: a test's store is let go of with its root,
        // once the session that used it has ended, so that the next test's stores fit.
        let store = crate::store::pairing_store(self.0.clone());
        let until = Instant::now() + Duration::from_secs(5);
        store.let_go_if_idle();
        while store.is_held() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
            store.let_go_if_idle();
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn wait_for(what: &str, is_so: impl FnMut() -> bool) {
    wait_for_within(PATIENCE, what, is_so);
}

fn wait_until(due: Instant) {
    loop {
        let left = due.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        #[cfg(target_os = "macos")]
        std::thread::sleep((left / 5).clamp(Duration::from_micros(200), Duration::from_millis(2)));
        #[cfg(not(target_os = "macos"))]
        std::thread::sleep(left);
    }
}

/// `wait_for` for something that cannot happen before `span` is out.
fn wait_for_within(span: Duration, what: &str, mut is_so: impl FnMut() -> bool) {
    let until = Instant::now() + span;
    while !is_so() {
        assert!(Instant::now() < until, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The log lines the core wrote.
#[derive(Default)]
struct Lines {
    written: Mutex<Vec<String>>,
    /// A shell whose log call takes a while over the line that says the session ended.
    is_slow_over_the_end: AtomicBool,
}

impl LogSink for Lines {
    fn log(&self, _level: LogLevel, category: LogCategory, message: String) {
        if self.is_slow_over_the_end.load(Ordering::Acquire) && message.starts_with("state ended") {
            std::thread::sleep(Duration::from_millis(300));
        }
        let line = format!("{}: {message}", category.name());
        self.written.lock().unwrap().push(line);
    }
}

/// What a shell supplies: a store root of the test's own, and one interface, loopback,
/// which the test can take away.
struct Shell {
    root: String,
    lines: Arc<Lines>,
    has_interface: AtomicBool,
    /// The viewer's private runtime directory, for the `development` feature.
    observation: Option<String>,
    /// This computer's clipboard, for a shell that has one to offer.
    clipboard: Option<Arc<session::Pasteboard>>,
    /// The folder of the viewer's settings, for a shell that keeps them.
    settings: Option<String>,
    /// The platform says this computer's network is metered, which the test can change.
    is_metered: AtomicBool,
}

impl PlatformServices for Shell {
    fn pairing_store_root(&self) -> String {
        self.root.clone()
    }
    fn device_name(&self) -> String {
        "viewer".into()
    }
    fn network_path(&self) -> NetworkPath {
        NetworkPath {
            class: InterfaceClass::Unknown,
            is_expensive: self.is_metered.load(Ordering::Acquire),
            is_constrained: false,
        }
    }
    fn local_interfaces(&self) -> Vec<LocalInterface> {
        if !self.has_interface.load(Ordering::Acquire) {
            return Vec::new();
        }
        let address = |address: IpAddr, prefix_len| InterfaceAddress {
            address,
            prefix_len,
        };
        vec![LocalInterface {
            index: 1,
            class: InterfaceClass::Other,
            is_tunnel: false,
            is_up: true,
            addresses: vec![
                address(Ipv4Addr::LOCALHOST.into(), 8),
                address(Ipv6Addr::LOCALHOST.into(), 128),
            ],
        }]
    }
    fn log_sink(&self) -> Arc<dyn LogSink> {
        self.lines.clone()
    }
    fn route_interface(&self, _destination: IpAddr) -> Option<u32> {
        None
    }
    fn observation_directory(&self) -> Option<String> {
        self.observation.clone()
    }
    fn clipboard(&self) -> Option<Arc<dyn crate::facade::PlatformClipboard>> {
        let clipboard = self.clipboard.clone()?;
        Some(clipboard)
    }
    fn settings_root(&self) -> Option<String> {
        self.settings.clone()
    }
}

/// A shell whose store is the one at `root`, with loopback as its interface.
fn shell(root: &Root) -> Arc<Shell> {
    Arc::new(Shell {
        root: root.0.to_str().unwrap().to_owned(),
        lines: Arc::default(),
        has_interface: AtomicBool::new(true),
        observation: None,
        clipboard: None,
        settings: None,
        is_metered: AtomicBool::new(false),
    })
}

/// The events a shell was given, in order.
#[derive(Default)]
struct Seen {
    states: Mutex<Vec<SessionState>>,
    stats: Mutex<Vec<SessionStats>>,
    cursor: Mutex<Vec<CursorEvent>>,
    clipboard: Mutex<Vec<ClipboardEvent>>,
    input: Mutex<Vec<InputState>>,
    paths: Mutex<Vec<PathInfo>>,
    quality: Mutex<Vec<QualityStatus>>,
    notices: Mutex<Vec<Option<QualityNotice>>>,
    audio: Mutex<Vec<AudioState>>,
    #[cfg(not(feature = "bindings"))]
    mic: Mutex<Vec<MicUiState>>,
    /// The host's lists and the ends of switches, which a binding's trait does not give.
    displays: Mutex<Vec<DisplayList>>,
    switches: Mutex<Vec<DisplaySwitch>>,
    /// The application window's states, which a binding's trait does not give either.
    app_windows: Mutex<Vec<AppWindow>>,
    /// A shell whose callback panics: the panic is the session thread's.
    panics_on_stats: AtomicBool,
    /// A shell whose `on_input` panics, on whichever thread tells it.
    panics_on_input: AtomicBool,
}

impl SessionEvents for Seen {
    fn on_state(&self, state: SessionState) {
        self.states.lock().unwrap().push(state);
    }
    fn on_stats(&self, stats: SessionStats) {
        assert!(
            !self.panics_on_stats.load(Ordering::Acquire),
            "a shell that panics in on_stats"
        );
        self.stats.lock().unwrap().push(stats);
    }
    fn on_cursor(&self, event: CursorEvent) {
        self.cursor.lock().unwrap().push(event);
    }
    fn on_clipboard(&self, event: ClipboardEvent) {
        self.clipboard.lock().unwrap().push(event);
    }
    fn on_input(&self, state: InputState) {
        self.input.lock().unwrap().push(state);
        assert!(
            !self.panics_on_input.load(Ordering::Acquire),
            "a shell that panics in on_input"
        );
    }
    fn on_path(&self, path: PathInfo) {
        self.paths.lock().unwrap().push(path);
    }
    fn on_quality(&self, status: QualityStatus) {
        self.quality.lock().unwrap().push(status);
    }
    fn on_notice(&self, notice: Option<QualityNotice>) {
        self.notices.lock().unwrap().push(notice);
    }
    fn on_audio(&self, state: AudioState) {
        self.audio.lock().unwrap().push(state);
    }
    #[cfg(not(feature = "bindings"))]
    fn on_mic(&self, state: MicUiState) {
        self.mic.lock().unwrap().push(state);
    }
    #[cfg(not(feature = "bindings"))]
    fn on_displays(&self, list: DisplayList) {
        self.displays.lock().unwrap().push(list);
    }
    #[cfg(not(feature = "bindings"))]
    fn on_display_switched(&self, switch: DisplaySwitch) {
        self.switches.lock().unwrap().push(switch);
    }
    #[cfg(not(feature = "bindings"))]
    fn on_app_window(&self, window: AppWindow) {
        self.app_windows.lock().unwrap().push(window);
    }
}

impl Seen {
    fn audio(&self) -> Vec<AudioState> {
        self.audio.lock().unwrap().clone()
    }

    #[cfg(not(feature = "bindings"))]
    fn mic(&self) -> Vec<MicUiState> {
        self.mic.lock().unwrap().clone()
    }

    fn states(&self) -> Vec<SessionState> {
        self.states.lock().unwrap().clone()
    }

    fn cursor(&self) -> Vec<CursorEvent> {
        self.cursor.lock().unwrap().clone()
    }

    fn clipboard(&self) -> Vec<ClipboardEvent> {
        self.clipboard.lock().unwrap().clone()
    }

    fn input(&self) -> Vec<InputState> {
        self.input.lock().unwrap().clone()
    }

    fn paths(&self) -> Vec<PathInfo> {
        self.paths.lock().unwrap().clone()
    }

    fn quality(&self) -> Vec<QualityStatus> {
        self.quality.lock().unwrap().clone()
    }

    fn notices(&self) -> Vec<Option<QualityNotice>> {
        self.notices.lock().unwrap().clone()
    }

    fn wait_for_state(&self, state: SessionState) {
        wait_for(&format!("{state:?}"), || self.states().contains(&state));
    }
}

/// What a presenter did with a sink's calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    Began(u32),
    Presenting(u32),
    Ended(u32, u32),
    Frame,
    /// The sink is inside its `attached` call, and holds it.
    Attaching,
    /// The sink is about to return from its `attached` call.
    Attached,
    /// A detach of the sink returned.
    Detached,
}

const PRESENTS: u32 = 0;
const FAILS_TO_DECODE: u32 = 1;
const HOLDS_THE_FRAME: u32 = 2;
/// Decodes for 30 ms before it reports, so its attempt's receive thread is nearly always
/// inside a frame call with reports still to make.
const TAKES_ITS_TIME: u32 = 3;
/// Holds its `attached` call until it is released.
const HOLDS_THE_ATTACH: u32 = 4;
/// Presents every second frame; of the rest, every second one is decoded hidden (never
/// meant to be shown) and the others are decoded and left unshown.
const PRESENTS_EVERY_SECOND_FRAME: u32 = 5;
/// Reports every frame decoded and none presented, as a presenter whose display has not said
/// when it showed a frame.
const DECODES_ONLY: u32 = 6;
/// Reports every frame decoded while its layer is hidden.
const DECODES_HIDDEN: u32 = 7;
/// Fails every HEVC frame and presents every other, as a presenter whose hardware says it
/// decodes HEVC and then cannot.
const FAILS_TO_DECODE_HEVC: u32 = 8;

/// A presenter behind the C frame interface. It reports from inside the frame call, which
/// the header allows, and can be told to fail every decode or to hold a frame call.
struct Presenter {
    calls: Mutex<Vec<Call>>,
    /// The filters the core gave it, in order.
    filters: Mutex<Vec<u32>>,
    /// When each frame it presented was presented, with the frame's `layout_gen`.
    shown: Mutex<Vec<(Instant, u16)>>,
    /// When each frame was decoded, with its `layout_gen`, for a presenter that only decodes.
    decoded: Mutex<Vec<(Instant, u16)>>,
    reports: Mutex<Option<Reports>>,
    /// The codec of each frame it was given, in order.
    codecs: Mutex<Vec<u16>>,
    /// What the picture's probe rectangle shows now, for a presenter that can say. None
    /// until a test sets it: the presenter then cannot say.
    luma: Mutex<Option<Box<dyn Fn() -> f64 + Send>>>,
    behaviour: AtomicU32,
    is_released: Mutex<bool>,
    released: Condvar,
}

#[derive(Clone, Copy)]
struct Reports(*const RdxFrameReports);
// SAFETY: the reports struct lives in the session until the sink is detached, and its
// functions may be called from any thread.
unsafe impl Send for Reports {}

impl Presenter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            filters: Mutex::new(Vec::new()),
            shown: Mutex::new(Vec::new()),
            decoded: Mutex::new(Vec::new()),
            reports: Mutex::new(None),
            codecs: Mutex::new(Vec::new()),
            luma: Mutex::new(None),
            behaviour: AtomicU32::new(PRESENTS),
            is_released: Mutex::new(false),
            released: Condvar::new(),
        })
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    /// The calls with each run of frames as one `Frame`.
    fn outline(&self) -> Vec<Call> {
        let mut outline = self.calls();
        outline.dedup_by(|next, last| *next == Call::Frame && *last == Call::Frame);
        outline
    }

    fn sink(self: &Arc<Self>) -> RdxFrameSink {
        RdxFrameSink {
            struct_size: size_of::<RdxFrameSink>() as u32,
            sink: Arc::as_ptr(self).cast_mut().cast(),
            frame: Some(presenter_frame),
            sample: Some(presenter_sample),
            attached: Some(presenter_attached),
            attempt_began: Some(presenter_began),
            attempt_presenting: Some(presenter_presenting),
            attempt_ended: Some(presenter_ended),
            set_filter: Some(presenter_set_filter),
            // As a Mac's presenter, which decodes HEVC in hardware; the harness host encodes
            // H.264 alone unless a test gives it more.
            decoders: 1 << (crate::frame_sink::RDX_FRAME_CODEC_HEVC - 1),
        }
    }

    fn release(&self) {
        *self.is_released.lock().unwrap() = true;
        self.released.notify_all();
    }

    /// Reports the display's refresh rate as a presenter does when it first learns it and
    /// when its window moves to another display. Not before the sink is attached.
    fn report_display_refresh(&self, hz: u32) {
        let Some(Reports(reports)) = *self.reports.lock().unwrap() else {
            panic!("the sink was not attached");
        };
        // SAFETY: the reports struct is the session's, which outlives its sink's calls; the
        // function is the core's own with its own context.
        unsafe {
            let reports = &*reports;
            reports.display_refresh_hz.unwrap()(reports.context, hz);
        }
    }
}

/// # Safety
///
/// `sink` is the pointer of a sink [`Presenter::sink`] made, whose presenter is alive.
unsafe fn presenter<'a>(sink: *mut c_void) -> &'a Presenter {
    // SAFETY: by the contract above.
    unsafe { &*sink.cast::<Presenter>().cast_const() }
}

unsafe extern "C" fn presenter_sample(
    sink: *mut c_void,
    _frame_id: u32,
    _x0: f64,
    _y0: f64,
    _x1: f64,
    _y1: f64,
    luma: *mut f64,
) -> i32 {
    // SAFETY: the core calls with the sink it was given and a place for one number.
    let (presenter, luma) = unsafe { (presenter(sink), &mut *luma) };
    match &*presenter.luma.lock().unwrap() {
        Some(shows) => {
            *luma = shows();
            0
        }
        None => 1,
    }
}

unsafe extern "C" fn presenter_attached(sink: *mut c_void, reports: *const RdxFrameReports) {
    // SAFETY: the core calls with the sink it was given.
    let presenter = unsafe { presenter(sink) };
    *presenter.reports.lock().unwrap() = Some(Reports(reports));
    if presenter.behaviour.load(Ordering::Acquire) == HOLDS_THE_ATTACH {
        presenter.calls.lock().unwrap().push(Call::Attaching);
        let mut is_released = presenter.is_released.lock().unwrap();
        while !*is_released {
            is_released = presenter.released.wait(is_released).unwrap();
        }
        presenter.calls.lock().unwrap().push(Call::Attached);
    }
}

unsafe extern "C" fn presenter_set_filter(sink: *mut c_void, filter: u32) {
    // SAFETY: the core calls with the sink it was given.
    let presenter = unsafe { presenter(sink) };
    presenter.filters.lock().unwrap().push(filter);
}

unsafe extern "C" fn presenter_began(sink: *mut c_void, attempt: u32) {
    // SAFETY: the core calls with the sink it was given.
    let presenter = unsafe { presenter(sink) };
    presenter.calls.lock().unwrap().push(Call::Began(attempt));
}

unsafe extern "C" fn presenter_presenting(sink: *mut c_void, attempt: u32) {
    // SAFETY: the core calls with the sink it was given.
    let presenter = unsafe { presenter(sink) };
    presenter
        .calls
        .lock()
        .unwrap()
        .push(Call::Presenting(attempt));
}

unsafe extern "C" fn presenter_ended(sink: *mut c_void, attempt: u32, reason: u32) {
    // SAFETY: the core calls with the sink it was given.
    let presenter = unsafe { presenter(sink) };
    presenter
        .calls
        .lock()
        .unwrap()
        .push(Call::Ended(attempt, reason));
}

unsafe extern "C" fn presenter_frame(sink: *mut c_void, frame: *const RdxFrame) {
    // SAFETY: the core calls with the sink it was given and a frame that lives for the call.
    let (presenter, frame) = unsafe { (presenter(sink), &*frame) };
    presenter.calls.lock().unwrap().push(Call::Frame);
    presenter.codecs.lock().unwrap().push(frame.codec);
    let Some(Reports(reports)) = *presenter.reports.lock().unwrap() else {
        return;
    };
    // SAFETY: the reports struct is the session's, which outlives its sink's calls.
    let reports = unsafe { &*reports };
    let now = crate::frame_sink::now_us();
    let behaviour = presenter.behaviour.load(Ordering::Acquire);
    if behaviour == TAKES_ITS_TIME {
        std::thread::sleep(Duration::from_millis(30));
    }
    let failing = match behaviour {
        FAILS_TO_DECODE_HEVC => Some(crate::frame_sink::RDX_FRAME_CODEC_HEVC),
        _ => None,
    };
    let behaviour = match failing {
        Some(codec) if u32::from(frame.codec) == codec => FAILS_TO_DECODE,
        Some(_) => PRESENTS,
        None => behaviour,
    };
    match behaviour {
        FAILS_TO_DECODE => {
            // SAFETY: the core's own report function with its own context.
            unsafe { reports.decode_failed.unwrap()(reports.context, frame.frame_id) };
        }
        HOLDS_THE_FRAME => {
            let mut is_released = presenter.is_released.lock().unwrap();
            while !*is_released {
                is_released = presenter.released.wait(is_released).unwrap();
            }
        }
        PRESENTS_EVERY_SECOND_FRAME => {
            let is_shown = frame.frame_id % 2 == 1;
            let is_hidden = frame.frame_id % 4 == 2;
            // SAFETY: the core's own report functions with their own context.
            unsafe {
                reports.decoded.unwrap()(
                    reports.context,
                    frame.frame_id,
                    now,
                    i32::from(is_hidden),
                    1280,
                    800,
                );
                if is_shown {
                    reports.presented.unwrap()(reports.context, frame.frame_id, now, 0);
                }
            }
        }
        DECODES_ONLY | DECODES_HIDDEN => {
            let decoded = (Instant::now(), frame.layout_gen);
            presenter.decoded.lock().unwrap().push(decoded);
            let is_hidden = behaviour == DECODES_HIDDEN;
            // SAFETY: the core's own report function with its own context.
            unsafe {
                reports.decoded.unwrap()(
                    reports.context,
                    frame.frame_id,
                    now,
                    i32::from(is_hidden),
                    1280,
                    800,
                );
            }
        }
        _ => {
            // Noted before it is reported: the core may answer the report before this thread
            // runs again.
            let shown = (Instant::now(), frame.layout_gen);
            presenter.shown.lock().unwrap().push(shown);
            // SAFETY: the core's own report functions with their own context.
            unsafe {
                reports.decoded.unwrap()(reports.context, frame.frame_id, now, 0, 1280, 800);
                reports.presented.unwrap()(reports.context, frame.frame_id, now, 0);
            }
        }
    }
}

/// One viewer: a paired store, a session joined through the facade, and its presenter.
struct Viewer {
    session: Arc<ViewerSession>,
    handle: *mut RdxViewerSession,
    presenter: Arc<Presenter>,
    seen: Arc<Seen>,
    shell: Arc<Shell>,
    _root: Root,
}

impl Viewer {
    /// Pairs with `host` and joins it. The presenter is attached before the first frame
    /// can arrive.
    fn join(host: &Host) -> Self {
        Self::join_with(host, true)
    }

    fn join_with(host: &Host, has_interface: bool) -> Self {
        Self::start(host, has_interface, None, |_| {})
    }

    /// Joins `host`. `observation` is the viewer's private runtime directory, and `after`
    /// runs on the session as soon as `start` returned: before the session could join.
    fn start(
        host: &Host,
        has_interface: bool,
        observation: Option<String>,
        after: impl FnOnce(&ViewerSession),
    ) -> Self {
        let root = Root::new("viewer");
        pair(&root, host.route);
        Self::start_paired(root, host, has_interface, observation, after)
    }

    /// Pairs with `host` and joins it from a shell that offers `clipboard` as this
    /// computer's clipboard.
    fn join_having(host: &Host, clipboard: Arc<session::Pasteboard>) -> Self {
        let root = Root::new("viewer");
        pair(&root, host.route);
        let shell = Shell {
            root: root.0.to_str().unwrap().to_owned(),
            lines: Arc::default(),
            has_interface: AtomicBool::new(true),
            observation: None,
            clipboard: Some(clipboard),
            settings: None,
            is_metered: AtomicBool::new(false),
        };
        Self::start_from(root, host, shell, |_| {})
    }

    /// Joins `host` from the store at `root`, which was paired with it.
    fn start_paired(
        root: Root,
        host: &Host,
        has_interface: bool,
        observation: Option<String>,
        after: impl FnOnce(&ViewerSession),
    ) -> Self {
        let shell = Shell {
            root: root.0.to_str().unwrap().to_owned(),
            lines: Arc::default(),
            has_interface: AtomicBool::new(has_interface),
            observation,
            clipboard: None,
            settings: None,
            is_metered: AtomicBool::new(false),
        };
        Self::start_from(root, host, shell, after)
    }

    /// Joins `host` from a store at `root` paired with it, from a shell that keeps its
    /// settings as the apps' shells do, with `reconnect_for_secs` saved. The settings'
    /// folder is the caller's to hold.
    fn start_saving(root: Root, host: &Host, reconnect_for_secs: u32) -> (Self, Root) {
        let settings = Root::new("settings");
        let saved = rdx_devices::settings::ViewerSettings {
            reconnect_for_secs,
            ..Default::default()
        };
        rdx_devices::settings::save(&settings.0, &saved).unwrap();
        let shell = Shell {
            root: root.0.to_str().unwrap().to_owned(),
            lines: Arc::default(),
            has_interface: AtomicBool::new(true),
            observation: None,
            clipboard: None,
            settings: Some(settings.0.to_str().unwrap().to_owned()),
            is_metered: AtomicBool::new(false),
        };
        (Self::start_from(root, host, shell, |_| {}), settings)
    }

    /// Joins `host` from `shell`, whose store at `root` was paired with it.
    fn start_from(
        root: Root,
        host: &Host,
        shell: Shell,
        after: impl FnOnce(&ViewerSession),
    ) -> Self {
        Self::start_with(root, host, shell, StartOptions::default(), after)
    }

    /// [`Self::start_from`] with `options`. `root` is the viewer's to hold: `shell` may name
    /// the store of another, which then holds it.
    fn start_with(
        root: Root,
        host: &Host,
        shell: Shell,
        options: StartOptions,
        after: impl FnOnce(&ViewerSession),
    ) -> Self {
        let target = Target::lan(host.route.to_string());
        Self::start_at(root, target, shell, options, after)
    }

    /// Joins `target` from `shell`, whose store at `root` holds its pairings.
    fn start_at(
        root: Root,
        target: Target,
        shell: Shell,
        options: StartOptions,
        after: impl FnOnce(&ViewerSession),
    ) -> Self {
        Self::start_at_decoding(root, target, shell, options, after, 1 << 1)
    }

    fn start_at_decoding(
        root: Root,
        target: Target,
        shell: Shell,
        options: StartOptions,
        after: impl FnOnce(&ViewerSession),
        decoders: u32,
    ) -> Self {
        let extras = StartExtras::default();
        Self::start_asking(root, target, shell, (options, extras), after, decoders)
    }

    /// [`Self::start_at_decoding`] with what a Rust caller asks beyond the options.
    fn start_asking(
        root: Root,
        target: Target,
        shell: Shell,
        (options, extras): (StartOptions, StartExtras),
        after: impl FnOnce(&ViewerSession),
        decoders: u32,
    ) -> Self {
        let shell = Arc::new(shell);
        let seen = Arc::new(Seen::default());
        let session = ViewerSession::started_with(
            target,
            options,
            extras,
            shell.clone(),
            seen.clone(),
            (Asking::Found, crate::run::Loopback::HARNESS),
        )
        .unwrap();
        after(&session);
        let presenter = Presenter::new();
        let handle = retain_session(&session);
        // SAFETY: a handle that was just retained, and a whole sink.
        let sink = RdxFrameSink {
            decoders,
            ..presenter.sink()
        };
        let refused = unsafe { rdx_viewer_session_attach_frame_sink(handle, &sink) };
        assert_eq!(refused, 0);
        Self {
            session,
            handle,
            presenter,
            seen,
            shell,
            _root: root,
        }
    }

    fn lines(&self) -> Vec<String> {
        self.shell.lines.written.lock().unwrap().clone()
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.session.close();
        self.presenter.release();
        // SAFETY: the handle is this viewer's own, released once, after the detach.
        unsafe {
            rdx_viewer_session_detach_frame_sink(self.handle);
            release_session(self.handle);
        }
    }
}

fn presenter_session() -> (Arc<ViewerSession>, Root) {
    let root = Root::new("presenter-port");
    let shell = Arc::new(Shell {
        root: root.0.to_str().unwrap().to_owned(),
        lines: Arc::default(),
        has_interface: AtomicBool::new(false),
        observation: None,
        clipboard: None,
        settings: None,
        is_metered: AtomicBool::new(false),
    });
    let session = ViewerSession::start(
        Target::lan("192.0.2.1"),
        StartOptions::default(),
        shell,
        Arc::new(Seen::default()),
    )
    .unwrap();
    session.close();
    (session, root)
}

/// A sink of ABI version 1, which ends before `decoders`, is refused: the core would read
/// past it. The same sink at the full size attaches.
#[test]
fn presenter_port_attaches_a_sink_through_the_c_interface() {
    let (session, _root) = presenter_session();
    let presenter = Presenter::new();
    let port = session.clone().presenter_port();
    assert_ne!(port, 0, "the facade must retain a presenter handle");
    let handle = port as usize as *mut RdxViewerSession;
    let version_1 = RdxFrameSink {
        struct_size: std::mem::offset_of!(RdxFrameSink, decoders) as u32,
        ..presenter.sink()
    };
    // SAFETY: the facade's retained handle and a sink kept alive until detach.
    unsafe {
        assert_ne!(rdx_viewer_session_attach_frame_sink(handle, &version_1), 0);
        assert_eq!(
            rdx_viewer_session_attach_frame_sink(handle, &presenter.sink()),
            0
        );
        rdx_viewer_session_detach_frame_sink(handle);
        release_session(handle);
    }
}

#[test]
fn presenter_port_requires_detach_and_can_be_released_only_once() {
    let (session, _root) = presenter_session();
    let presenter = Presenter::new();
    let handle = session.clone().presenter_port() as usize as *mut RdxViewerSession;
    assert!(!handle.is_null());
    assert_ne!(rdx_viewer_session_release_presenter_port(handle), 0);
    // SAFETY: the facade's retained handle and a sink kept alive until detach. A released
    // handle is also accepted by the C boundary, which must refuse it without reading it.
    unsafe {
        assert_eq!(
            rdx_viewer_session_attach_frame_sink(handle, &presenter.sink()),
            0
        );
        assert_ne!(rdx_viewer_session_release_presenter_port(handle), 0);
        rdx_viewer_session_detach_frame_sink(handle);
        assert_eq!(rdx_viewer_session_release_presenter_port(handle), 0);
        assert_ne!(rdx_viewer_session_release_presenter_port(handle), 0);
        let next = session.clone().presenter_port() as usize as *mut RdxViewerSession;
        assert_ne!(next, handle);
        assert_ne!(
            rdx_viewer_session_attach_frame_sink(handle, &presenter.sink()),
            0
        );
        rdx_viewer_session_detach_frame_sink(handle);
        assert_eq!(
            rdx_viewer_session_attach_frame_sink(next, &presenter.sink()),
            0
        );
        rdx_viewer_session_detach_frame_sink(next);
        assert_eq!(rdx_viewer_session_release_presenter_port(next), 0);
    }
}

/// A session has one sink, and each port is a handle of its own: the sink belongs to the
/// port it was attached through. A second port's attach is refused while the first holds
/// the sink, and its detach leaves that sink where it is: a shell that makes a second port
/// and tidies it up must not take the picture from the first. A port that attached nothing
/// can still be detached and given back.
#[test]
fn a_port_that_attached_nothing_detaches_nothing_and_can_be_given_back() {
    let (session, _root) = presenter_session();
    let (first, second) = (Presenter::new(), Presenter::new());
    let holder = session.clone().presenter_port() as usize as *mut RdxViewerSession;
    let other = session.clone().presenter_port() as usize as *mut RdxViewerSession;
    // SAFETY: the facade's retained handles, and sinks kept alive until their detach.
    unsafe {
        assert_eq!(
            rdx_viewer_session_attach_frame_sink(holder, &first.sink()),
            0
        );
        assert_ne!(
            rdx_viewer_session_attach_frame_sink(other, &second.sink()),
            0
        );
        rdx_viewer_session_detach_frame_sink(other);
        assert_ne!(
            rdx_viewer_session_attach_frame_sink(other, &second.sink()),
            0,
            "the first port's sink is still attached"
        );
        assert_eq!(rdx_viewer_session_release_presenter_port(other), 0);
        rdx_viewer_session_detach_frame_sink(holder);
        assert_eq!(rdx_viewer_session_release_presenter_port(holder), 0);
    }
}

/// An audio port holds a reference to its session of its own and is given back once; it is
/// no presenter port, so neither interface takes the other's port for a session: a shell that
/// mixes the two up attaches nothing and releases nothing it did not mean to.
#[test]
fn an_audio_port_holds_its_session_until_it_is_given_back_once() {
    let (session, _root) = presenter_session();
    let held = Arc::strong_count(&session);
    let port = session.clone().audio_port();
    assert_ne!(port, 0, "the facade must make an audio port");
    assert_eq!(
        Arc::strong_count(&session),
        held + 1,
        "the port holds the session"
    );
    let audio = port as usize as *mut RdxViewerSession;
    let presenter = Presenter::new();
    let presenter_port = session.clone().presenter_port() as usize as *mut RdxViewerSession;
    assert_ne!(audio, presenter_port);
    // SAFETY: the facade's retained handles and a sink kept alive until detach; the C
    // boundary refuses a port of the other interface without reading it.
    unsafe {
        assert_ne!(
            rdx_viewer_session_attach_frame_sink(audio, &presenter.sink()),
            0,
            "an audio port names no session to the frame interface"
        );
        rdx_viewer_session_detach_frame_sink(audio);
        assert_ne!(rdx_viewer_session_release_presenter_port(audio), 0);
        rdx_viewer_session_detach_frame_sink(presenter_port);
    }
    assert_ne!(
        rdx_viewer_session_release_audio_port(presenter_port),
        0,
        "a presenter port names no session to the audio interface"
    );
    assert_eq!(rdx_viewer_session_release_presenter_port(presenter_port), 0);
    assert_eq!(rdx_viewer_session_release_audio_port(audio), 0);
    assert_eq!(
        Arc::strong_count(&session),
        held,
        "the release gives the session back"
    );
    assert_ne!(rdx_viewer_session_release_audio_port(audio), 0);
    assert_ne!(
        rdx_viewer_session_release_audio_port(std::ptr::null_mut()),
        0
    );
    let next = session.clone().audio_port();
    assert_ne!(next, port, "a released port is never made again");
    assert_eq!(
        rdx_viewer_session_release_audio_port(next as usize as *mut RdxViewerSession),
        0
    );
}

/// The device's callback is always given every frame it asks for: a session with nothing to
/// play renders silence, never leaves the device's buffer as it found it. A null buffer is
/// given nothing.
#[test]
fn the_audio_render_fills_every_frame_it_is_asked_for() {
    let (session, _root) = presenter_session();
    let port = session.clone().audio_port() as usize as *mut RdxViewerSession;
    const FRAMES: u32 = 480;
    let mut out = vec![0.5_f32; FRAMES as usize * 2 + 1];
    // SAFETY: a port of this session, not yet released, and a buffer of `FRAMES * 2` floats
    // with one more after them that must stay as it was.
    unsafe {
        assert_eq!(
            rdx_viewer_audio_render(port, out.as_mut_ptr(), FRAMES, crate::clock::now_us()),
            FRAMES
        );
        assert!(out[..FRAMES as usize * 2]
            .iter()
            .all(|&sample| sample == 0.0));
        assert_eq!(
            out[FRAMES as usize * 2],
            0.5,
            "nothing past the frames asked for"
        );
        assert_eq!(
            rdx_viewer_audio_render(port, std::ptr::null_mut(), FRAMES, 0),
            0
        );
    }
    assert_eq!(rdx_viewer_session_release_audio_port(port), 0);
}

/// A detach through a handle whose attach is still inside the sink's `attached` call waits
/// for that attach, and then detaches what it attached. One that returned at once would
/// leave a sink attached that its owner takes for detached, and destroys.
#[test]
fn a_detach_waits_for_the_attach_through_its_handle_that_is_under_way() {
    let (session, _root) = presenter_session();
    let presenter = Presenter::new();
    presenter
        .behaviour
        .store(HOLDS_THE_ATTACH, Ordering::Release);
    let handle = session.clone().presenter_port() as usize;
    let attaching = {
        let presenter = presenter.clone();
        std::thread::spawn(move || {
            let session = handle as *mut RdxViewerSession;
            // SAFETY: the facade's retained handle, and a sink alive until the detach.
            unsafe { rdx_viewer_session_attach_frame_sink(session, &presenter.sink()) }
        })
    };
    wait_for("the attach to be inside the sink", || {
        presenter.calls().contains(&Call::Attaching)
    });
    let detaching = {
        let presenter = presenter.clone();
        std::thread::spawn(move || {
            // SAFETY: the same handle; the call is not made from inside a sink call.
            unsafe { rdx_viewer_session_detach_frame_sink(handle as *mut RdxViewerSession) };
            presenter.calls.lock().unwrap().push(Call::Detached);
        })
    };
    // Room for a detach that does not wait to return first. One that waits cannot return
    // before the attach does, however long this is.
    std::thread::sleep(Duration::from_millis(100));
    presenter.release();
    assert_eq!(attaching.join().unwrap(), 0);
    detaching.join().unwrap();
    let in_order = [Call::Attaching, Call::Attached, Call::Detached];
    assert_eq!(presenter.calls(), in_order);
    // What the attach attached is detached: the session takes a sink again.
    let next = Presenter::new();
    let session = handle as *mut RdxViewerSession;
    // SAFETY: the same handle, detached above, and a sink alive until its detach.
    unsafe {
        assert_eq!(
            rdx_viewer_session_attach_frame_sink(session, &next.sink()),
            0
        );
        rdx_viewer_session_detach_frame_sink(session);
    }
    assert_eq!(rdx_viewer_session_release_presenter_port(session), 0);
}

#[test]
fn presenter_port_keeps_session_alive_after_the_facade_owner_is_dropped() {
    let (session, _root) = presenter_session();
    let weak = Arc::downgrade(&session);
    let handle = session.clone().presenter_port() as usize as *mut RdxViewerSession;
    assert!(!handle.is_null());
    drop(session);
    assert!(weak.upgrade().is_some());
    let presenter = Presenter::new();
    // SAFETY: the port owns its reference after the generated facade owner is gone; the
    // presenter remains alive until detach has returned.
    unsafe {
        assert_eq!(
            rdx_viewer_session_attach_frame_sink(handle, &presenter.sink()),
            0
        );
        rdx_viewer_session_detach_frame_sink(handle);
    }
    assert_eq!(rdx_viewer_session_release_presenter_port(handle), 0);
    assert!(weak.upgrade().is_none());
}

/// Pairs the store at `root` with the host at `route`, and lets go of the store. Gives back
/// the key the host knows that store's viewer by.
fn pair(root: &Root, route: SocketAddr) -> [u8; 44] {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let until = tokio::time::Instant::now() + Duration::from_secs(30);
        let channel = ExperimentalStoreChannel::Development;
        let helper = ExperimentalLanHelper::open(root.0.clone(), channel, until)
            .await
            .unwrap();
        let code = PairingCode::parse(CODE).unwrap();
        helper.pair(route, code, until).await.map(drop).unwrap();
        *helper.public_key()
    })
}

/// A store paired with `host`, and how many connections the host's port had seen by then:
/// what arrives after it is the session's joins.
fn paired(host: &Host) -> (Root, usize) {
    let root = Root::new("viewer");
    pair(&root, host.route);
    (root, host.seen.connections().len())
}

/// How many connections reached the host's port after the first `earlier`, looked at once a
/// join that is made again would have been: the first wait is 150 ms.
fn joins_after(host: &Host, earlier: usize) -> usize {
    std::thread::sleep(Duration::from_millis(400));
    host.seen.connections().len() - earlier
}

fn key_a() -> PhysicalKey {
    PhysicalKey::new(0x04).unwrap()
}

fn code(reason: AttemptReason) -> u32 {
    u32::from(reason.code())
}

/// The whole of a session, as the spec's "Session states and retry" and the facade's own
/// promises put it: it presents on the cheapest address the host lists, its presenter is
/// told the attempt before its frames, input reaches the host's desktop once the host
/// granted a lease, the view's size reaches the host, the numbers are the endpoint's, and
/// closing is a clean end at the host.
#[test]
fn a_session_presents_takes_input_and_ends_cleanly_when_closed() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(SessionState::Presenting);
    assert_eq!(viewer.session.state(), SessionState::Presenting);
    assert_eq!(viewer.seen.states(), [SessionState::Presenting]);
    assert_eq!(viewer.session.told(), None);
    assert_eq!(viewer.session.selected_path(), Some(PathClass::Wired));
    assert_eq!(viewer.session.tailscale_path(), None, "a LAN session");
    assert_eq!(viewer.session.host_key(), None, "TLS proved the key");
    let outline = viewer.presenter.outline();
    assert_eq!(outline[..2], [Call::Began(1), Call::Frame]);
    assert!(outline.contains(&Call::Presenting(1)), "{outline:?}");

    // A key pressed before the host's first grant is dropped, never queued: press until
    // one arrives.
    wait_for("the key at the host", || {
        viewer.session.key(0x04, KeyTransition::Down);
        viewer.session.key(0x04, KeyTransition::Up);
        let is_pressed = |action: &Action| {
            *action
                == Action::Key {
                    key: key_a(),
                    transition: KeyTransition::Down,
                }
        };
        host.seen.actions().iter().any(is_pressed)
    });
    viewer.session.viewport(1280, 800);
    let size = Viewport::Pixels {
        width: 1280,
        height: 800,
    };
    wait_for("the view's size at the host", || {
        host.seen.viewports() == [size]
    });

    wait_for("a second of numbers", || {
        let reported = viewer.seen.stats.lock().unwrap();
        reported.last().is_some_and(|stats| {
            stats
                .frames_received_per_second
                .is_some_and(|rate| rate > 30.0)
                && stats
                    .frames_presented_per_second
                    .is_some_and(|rate| rate > 30.0)
                && stats
                    .bitrate_received_bps
                    .is_some_and(|rate| rate > 100_000)
        })
    });
    let stats = viewer.session.stats();
    assert_eq!(stats.selected_path, Some(PathClass::Wired));
    assert_eq!(stats.datagram_size, Some(1200));
    assert_eq!(
        (stats.encoded_width, stats.encoded_height),
        (Some(1280), Some(800))
    );
    assert!(stats.rtt_us.is_some() && stats.receive_to_present_us.is_some());

    viewer.session.close();
    let closed = SessionState::Ended {
        reason: EndedReason::Closed,
    };
    assert_eq!(viewer.session.state(), closed, "from the call on");
    viewer.seen.wait_for_state(closed);
    wait_for("the host's clean end", || host.seen.has_ended_cleanly());
    let ended = Call::Ended(1, code(AttemptReason::UserStopped));
    wait_for("the attempt's end at the presenter", || {
        viewer.presenter.calls().last() == Some(&ended)
    });
    assert_eq!(viewer.seen.states(), [SessionState::Presenting, closed]);
    let lines = viewer.lines().join("\n");
    assert!(
        lines.contains("attempt 1 validated, path class wired"),
        "{lines}"
    );
    assert!(!lines.contains("127.") && !lines.contains("::1"), "{lines}");
    // A local path and the device's name are the platform's, and never in a line.
    assert!(!lines.contains(&viewer.shell.root), "{lines}");
    // Each kind of line is in its declared category: session states, the attempt's
    // lifecycle, the class its path validated on.
    for line in [
        "session: state presenting",
        "attempt: attempt 1 offered, datagram cap",
        "path: attempt 1 validated, path class wired",
        "session: state ended Closed",
    ] {
        assert!(lines.contains(line), "{line} in {lines}");
    }
}

/// A host that stops says so and closes right behind its word. The viewer is told what
/// the host said, whichever of the word and the closed connection it reads first.
#[test]
fn a_host_that_stops_is_said_to_have_stopped() {
    let host = Host::start(HostOptions::default());
    let (root, earlier) = paired(&host);
    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    viewer.seen.wait_for_state(SessionState::Presenting);
    host.send(Command::Stop);
    let stopped = SessionState::Ended {
        reason: EndedReason::HostStopped,
    };
    viewer.seen.wait_for_state(stopped);
    assert_eq!(viewer.session.told().as_deref(), Some("The host stopped."));
    assert_eq!(viewer.seen.states().last(), Some(&stopped));
    // A session that was admitted and is over joins nobody again.
    assert_eq!(joins_after(&host, earlier), 1);
}

/// A session whose connection to the host is lost after it presented keeps its window: it
/// says it is reconnecting, joins the host again 2 s after the loss by a new connection, and
/// presents again through the same presenter, its attempts counted on, without ending.
#[test]
fn a_session_whose_connection_is_lost_joins_again_and_presents_without_ending() {
    let host = Host::start(HostOptions::default());
    let (root, earlier) = paired(&host);
    let (viewer, _settings) = Viewer::start_saving(root, &host, 120);
    viewer.seen.wait_for_state(SessionState::Presenting);
    let lost_at = Instant::now();
    host.send(Command::LoseConnection);
    let reconnecting = SessionState::Recovering {
        reason: AttemptReason::LivenessTimeout,
    };
    viewer.seen.wait_for_state(reconnecting);
    // An attempt offered on the lost connection before its loss was read may take a number.
    let is_a_later_attempt = |call: &Call| matches!(call, Call::Presenting(id) if *id > 1);
    wait_for("the picture again", || {
        viewer.seen.states().last() == Some(&SessionState::Presenting)
            && viewer.presenter.outline().iter().any(is_a_later_attempt)
    });
    let joins = host.seen.connections()[earlier..].to_vec();
    assert_eq!(joins.len(), 2, "the join, and the one after the loss");
    assert!(joins[1] >= lost_at + Duration::from_secs(2));
    let states = viewer.seen.states();
    let is_over = |state: &SessionState| {
        matches!(
            state,
            SessionState::Failed { .. } | SessionState::Ended { .. }
        )
    };
    assert!(!states.iter().any(is_over), "{states:?}");
    assert_eq!(viewer.session.told(), None);
}

/// A host that turns away the join that follows a loss is not asked again: the session fails
/// at once for what the host answered, as a first join that it turned away does.
#[test]
fn a_lost_session_whose_host_turns_its_join_away_fails_at_once() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    let viewer_key = pair(&root, host.route);
    let earlier = host.seen.connections().len();
    let (viewer, _settings) = Viewer::start_saving(root, &host, 120);
    viewer.seen.wait_for_state(SessionState::Presenting);
    host.send(Command::LoseConnection);
    host.forget(viewer_key);
    let not_accepted = SessionState::Failed {
        reason: FailReason::PairingNotAccepted,
    };
    viewer.seen.wait_for_state(not_accepted);
    assert_eq!(viewer.seen.states().last(), Some(&not_accepted));
    // The next join would have been due 4 s after the one turned away.
    std::thread::sleep(Duration::from_millis(4500));
    assert_eq!(host.seen.connections().len() - earlier, 2);
}

/// A shell that keeps no settings (such as iOS) still rejoins after a lost connection using
/// the default reconnect window rather than ending `SignalingLost` immediately.
#[test]
fn a_session_of_a_shell_without_settings_rejoins_when_its_connection_is_lost() {
    let host = Host::start(HostOptions::default());
    let (root, earlier) = paired(&host);
    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    viewer.seen.wait_for_state(SessionState::Presenting);
    host.send(Command::LoseConnection);
    viewer.seen.wait_for_state(SessionState::Recovering {
        reason: AttemptReason::LivenessTimeout,
    });
    // The rejoin establishes a second connection to the host and presents again.
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.seen.connections().len() - earlier < 2 {
        assert!(
            Instant::now() < deadline,
            "shell without settings did not rejoin"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    viewer.session.close();
}

/// Closing a session that waits to join its host again after a loss, kept until the window
/// is closed, ends it at once, and no join follows.
#[test]
fn closing_a_lost_session_while_it_waits_to_join_again_ends_it_and_joins_no_more() {
    let host = Host::start(HostOptions::default());
    let (root, earlier) = paired(&host);
    let (viewer, _settings) = Viewer::start_saving(root, &host, 0);
    viewer.seen.wait_for_state(SessionState::Presenting);
    host.send(Command::LoseConnection);
    viewer.seen.wait_for_state(SessionState::Recovering {
        reason: AttemptReason::LivenessTimeout,
    });
    let closed_at = Instant::now();
    viewer.session.close();
    let closed = SessionState::Ended {
        reason: EndedReason::Closed,
    };
    viewer.seen.wait_for_state(closed);
    assert!(closed_at.elapsed() < Duration::from_millis(1500));
    // The join was due 2 s after the loss.
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(host.seen.connections().len() - earlier, 1);
    assert_eq!(viewer.seen.states().last(), Some(&closed));
}

/// Closing a lost session while its join is under way ends the join and the session at once.
#[test]
fn closing_a_lost_session_while_it_joins_again_ends_it_at_once() {
    let host = Host::start(HostOptions::default());
    let (root, earlier) = paired(&host);
    let (viewer, _settings) = Viewer::start_saving(root, &host, 0);
    viewer.seen.wait_for_state(SessionState::Presenting);
    host.hold_every_connection();
    host.send(Command::LoseConnection);
    wait_for("the join after the loss", || {
        host.seen.connections().len() - earlier == 2
    });
    let closed_at = Instant::now();
    viewer.session.close();
    let closed = SessionState::Ended {
        reason: EndedReason::Closed,
    };
    viewer.seen.wait_for_state(closed);
    assert!(closed_at.elapsed() < Duration::from_millis(1500));
    std::thread::sleep(Duration::from_millis(4500));
    assert_eq!(host.seen.connections().len() - earlier, 2);
}

/// The saved limit passing while a join after the loss is under way: a host whose port takes
/// connections and says nothing holds each join for its own 15 s, the second is under way
/// when the 30 s from the loss pass, and the session ends as a lost connection ended it.
#[test]
#[ignore = "waits out the real 30 s limit; run by hand: cargo test -- --ignored the_limit_passing_during"]
fn the_limit_passing_during_a_join_after_a_loss_ends_the_session_signaling_lost() {
    let host = Host::start(HostOptions::default());
    let (root, _) = paired(&host);
    let (viewer, _settings) = Viewer::start_saving(root, &host, 30);
    viewer.seen.wait_for_state(SessionState::Presenting);
    host.hold_every_connection();
    let lost_at = Instant::now();
    host.send(Command::LoseConnection);
    let lost = SessionState::Ended {
        reason: EndedReason::SignalingLost,
    };
    let until = lost_at + Duration::from_secs(45);
    while !viewer.seen.states().contains(&lost) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    let took = lost_at.elapsed();
    assert_eq!(viewer.seen.states().last(), Some(&lost));
    assert!(
        took >= Duration::from_secs(29) && took < Duration::from_secs(34),
        "{took:?}"
    );
}

/// A join that the network failed, here by closing the connection before the host's answer,
/// is made again after the attempts' waits, by a new connection each time, until the host
/// answers. The session stays `Connecting` meanwhile and says why, once, and says so again
/// when the host answered.
#[test]
fn a_join_the_network_failed_is_made_again_on_the_schedule_until_the_host_answers() {
    let host = Host::start(HostOptions::default());
    let (root, earlier) = paired(&host);
    host.close_next(3);
    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    viewer.seen.wait_for_state(SessionState::Presenting);
    let joins = host.seen.connections()[earlier..].to_vec();
    assert_eq!(joins.len(), 4, "three the network failed, and the fourth");
    for (pair, wait) in joins.windows(2).zip([150, 300, 600]) {
        assert!(pair[1] - pair[0] >= Duration::from_millis(wait), "{wait}");
    }
    let connecting = SessionState::Connecting;
    assert_eq!(
        viewer.seen.states(),
        [connecting, connecting, SessionState::Presenting],
        "once for the reason, and once for the host's answer"
    );
    assert_eq!(viewer.session.retrying(), None);
    assert_eq!(viewer.session.told(), None);
    let lines = viewer.lines().join("\n");
    for line in [
        "session: join 1 failed Unreachable, next in 150 ms",
        "session: join 2 failed Unreachable, next in 300 ms",
        "session: join 3 failed Unreachable, next in 600 ms",
        "session: state connecting, the join failed Unreachable",
        "session: state connecting, the host answered",
    ] {
        assert!(lines.contains(line), "{line} in {lines}");
    }
    assert!(!lines.contains("join 4 failed"), "{lines}");
}

/// Closing a session whose join is being made again ends it at once, in the middle of the
/// wait, and no join follows: the host's port sees nothing more of it.
#[test]
fn closing_a_session_whose_join_is_made_again_ends_it_at_once_and_joins_no_more() {
    let host = Host::start(HostOptions::default());
    let (root, earlier) = paired(&host);
    host.close_next(u32::MAX);
    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    // The wait after the fifth join is 2.4 s: long enough that neither a slow machine's
    // close nor its report of the end is taken for the wait running out.
    wait_for("the fifth join's failure", || {
        let lines = viewer.lines().join("\n");
        lines.contains("join 5 failed Unreachable, next in 2400 ms")
    });
    assert_eq!(viewer.session.state(), SessionState::Connecting);
    assert_eq!(viewer.session.retrying(), Some(FailReason::Unreachable));
    assert_eq!(
        viewer.session.told().as_deref(),
        Some("The host did not answer. Trying again.")
    );
    assert_eq!(
        viewer.seen.states(),
        [SessionState::Connecting],
        "said once, not for each join"
    );
    let closed_at = Instant::now();
    viewer.session.close();
    let closed = SessionState::Ended {
        reason: EndedReason::Closed,
    };
    viewer.seen.wait_for_state(closed);
    // The end is reported from inside the wait, well before the sixth join was due, and
    // with no sixth connection at the host by then.
    let reported_after = closed_at.elapsed();
    let joins = host.seen.connections().len() - earlier;
    assert!(
        reported_after < Duration::from_millis(1500),
        "{reported_after:?}"
    );
    assert_eq!(joins, 5);
    assert_eq!(viewer.session.retrying(), None);
    assert_eq!(viewer.session.told(), None);
    // Nor once the sixth join's time has passed.
    std::thread::sleep(Duration::from_millis(2600));
    assert_eq!(host.seen.connections().len() - earlier, 5);
    assert_eq!(viewer.seen.states(), [SessionState::Connecting, closed]);
}

/// While a join the network failed is made again, the session says what that join found at
/// the host's end: a connection the host's port closed before any answer is nothing that
/// answered, never a host that was slow to. Once the host admitted the session it says
/// nothing of the kind.
#[test]
fn a_join_whose_connection_was_closed_found_nothing_until_the_host_answered() {
    let host = Host::start(HostOptions::default());
    let (root, _) = paired(&host);
    host.close_next(5);
    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    let mut found = Vec::new();
    wait_for("the host's answer", || {
        let session = &viewer.session;
        let unanswered = session.unanswered();
        if session.retrying() == Some(FailReason::Unreachable) && found.last() != Some(&unanswered)
        {
            found.push(unanswered);
        }
        session.state() == SessionState::Presenting
    });
    assert!(found.contains(&Some(Unanswered::Nothing)), "{found:?}");
    assert!(!found.contains(&Some(Unanswered::Slow)), "{found:?}");
    assert_eq!(viewer.session.unanswered(), None);
}

/// A host whose port takes the connection and says nothing until the join's own 15 s pass,
/// as a host whose admission is all taken does, is a slow host while the join is made again;
/// once it answers, the session says nothing of the kind.
#[test]
fn a_join_the_host_took_and_did_not_answer_in_time_was_slow_until_the_host_answered() {
    let host = Host::start(HostOptions::default());
    let (root, _) = paired(&host);
    host.hold_every_connection();
    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    assert_eq!(viewer.session.unanswered(), None, "before any join failed");
    wait_for_within(Duration::from_secs(30), "the first join's failure", || {
        viewer.session.retrying() == Some(FailReason::Unreachable)
    });
    // The next join is held for its own 15 s as well.
    assert_eq!(viewer.session.unanswered(), Some(Unanswered::Slow));
    assert_eq!(viewer.session.state(), SessionState::Connecting);
    host.answer_every_connection();
    viewer.seen.wait_for_state(SessionState::Presenting);
    assert_eq!(viewer.session.retrying(), None);
    assert_eq!(viewer.session.unanswered(), None);
}

/// The limit under a join: a host whose port takes connections and says nothing holds each
/// join for its own 15 s. The second is under way when 30 s have passed since the session
/// started, is given up there, and the session fails for what the first failed with.
#[test]
#[ignore = "waits out the real 30 s limit; run by hand: cargo test -- --ignored a_join_that_is_under_way"]
fn a_join_that_is_under_way_at_the_limit_is_given_up_and_the_session_fails() {
    let host = Host::start(HostOptions::default());
    let (root, earlier) = paired(&host);
    host.hold_every_connection();
    let started = Instant::now();
    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    let failed = SessionState::Failed {
        reason: FailReason::Unreachable,
    };
    let until = started + Duration::from_secs(45);
    while !viewer.seen.states().contains(&failed) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    let took = started.elapsed();
    assert_eq!(viewer.seen.states(), [SessionState::Connecting, failed]);
    assert!(
        took >= Duration::from_secs(29) && took < Duration::from_secs(34),
        "{took:?}"
    );
    assert_eq!(host.seen.connections().len() - earlier, 2);
    assert_eq!(
        viewer.session.told().as_deref(),
        Some("The host did not answer.")
    );
    // What the first join found, which the second was given up before it found anything.
    assert_eq!(viewer.session.unanswered(), Some(Unanswered::Slow));
    let lines = viewer.lines().join("\n");
    assert!(
        lines.contains("join 2 failed Unreachable, final"),
        "{lines}"
    );
}

/// The fourth word. A host that turns LAN hosting off keeps the pairing, and the viewer
/// must not be told that the pairing was removed.
#[test]
fn a_host_that_turns_lan_hosting_off_ends_the_session_and_keeps_the_pairing() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(SessionState::Presenting);
    host.send(Command::TurnLanHostingOff);
    let off = SessionState::Ended {
        reason: EndedReason::LanHostingOff,
    };
    viewer.seen.wait_for_state(off);
    let told = viewer.session.told().unwrap();
    assert!(told.contains("turned LAN hosting off"), "{told}");
    assert!(
        told.contains("The pairing with that host is kept."),
        "{told}"
    );
}

/// A host that forgot this computer's pairing answers with its own key and ends its stream
/// on the viewer's proof. The person is told what to do about the pairing, and not that the host
/// did not answer, which would send them looking for a network fault. It is the host's
/// answer, so the host is asked once.
#[test]
fn a_host_that_forgot_the_pairing_is_said_not_to_have_accepted_it() {
    let host = Host::start(HostOptions::default());
    let root = Root::new("viewer");
    host.forget(pair(&root, host.route));
    let earlier = host.seen.connections().len();
    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    let not_accepted = SessionState::Failed {
        reason: FailReason::PairingNotAccepted,
    };
    viewer.seen.wait_for_state(not_accepted);
    assert_eq!(
        viewer.session.told().as_deref(),
        Some(
            "The host did not accept this computer's saved pairing. Forget the pairing on \
             this computer, then pair again with a new code from the host."
        )
    );
    assert_eq!(joins_after(&host, earlier), 1);
    assert_eq!(viewer.seen.states(), [not_accepted]);
}

/// A host that lets this device in and cannot run a session without a WebRTC peer answers
/// `Unavailable`. That is said as what it is, no attempt is made, and the host is not asked
/// a second time.
#[test]
fn a_host_without_direct_sessions_is_said_not_to_offer_them() {
    let host = Host::start(HostOptions {
        serves_direct: false,
        ..HostOptions::default()
    });
    let (root, earlier) = paired(&host);
    let viewer = Viewer::start_paired(root, &host, true, None, |_| {});
    let unavailable = SessionState::Failed {
        reason: FailReason::DirectUnavailable,
    };
    viewer.seen.wait_for_state(unavailable);
    assert_eq!(
        viewer.session.told().as_deref(),
        Some("That host does not offer Direct sessions.")
    );
    assert_eq!(joins_after(&host, earlier), 1);
    assert_eq!(viewer.seen.states(), [unavailable]);
}

/// A retry is a new attempt after the schedule's wait, and `decode_failure` is final after
/// four in a row (allowing full fallback across all four video codecs). The presenter is told
/// each attempt and each end.
#[test]
fn four_attempts_in_a_row_that_cannot_decode_fail_the_session() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join_with(&host, true);
    viewer
        .presenter
        .behaviour
        .store(FAILS_TO_DECODE, Ordering::Release);
    let reason = AttemptReason::DecodeFailure;
    let failed = SessionState::Failed {
        reason: FailReason::Attempt(reason),
    };
    viewer.seen.wait_for_state(failed);
    assert_eq!(
        viewer.seen.states(),
        [SessionState::Recovering { reason }, failed]
    );
    assert_eq!(
        viewer.session.told().as_deref(),
        Some("This computer could not decode the video.")
    );
    let ended = |attempt| Call::Ended(attempt, code(reason));
    let frames = Call::Frame;
    let outline = viewer.presenter.outline();
    let expected = [
        (Call::Began(1), frames, ended(1)),
        (Call::Began(2), frames, ended(2)),
        (Call::Began(3), frames, ended(3)),
        (Call::Began(4), frames, ended(4)),
    ]
    .map(|(began, frames, ended)| [began, frames, ended])
    .concat();
    assert_eq!(outline, expected);
    // Each offer waited out the schedule after the end before it: 150 ms, 300 ms, then 600 ms.
    let offers = host.seen.offers();
    assert_eq!(offers.len(), 4);
    assert!(offers[1] - offers[0] >= Duration::from_millis(150));
    assert!(offers[2] - offers[1] >= Duration::from_millis(300));
    assert!(offers[3] - offers[2] >= Duration::from_millis(600));
}

/// A host that takes the attempt's address out of its list stops the attempt
/// `superseded`. That is a move and not an end: the viewer offers again at once against
/// what is still listed, counts no failure and says nothing of one.
#[test]
fn an_attempt_the_host_moves_is_offered_again_and_no_failure_is_said() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(SessionState::Presenting);
    assert_eq!(viewer.session.selected_path(), Some(PathClass::Wired));
    host.send(Command::List(vec![host::tailnet()]));
    let moved = SessionState::Recovering {
        reason: AttemptReason::Superseded,
    };
    viewer.seen.wait_for_state(moved);
    assert_eq!(viewer.session.told(), None);
    wait_for("the second attempt presenting", || {
        viewer.seen.states() == [SessionState::Presenting, moved, SessionState::Presenting]
    });
    wait_for("the path of the second attempt", || {
        viewer.session.selected_path() == Some(PathClass::Tailscale)
    });
    let lines = viewer.lines().join("\n");
    assert!(
        lines.contains("attempt 1 moved to another address"),
        "{lines}"
    );
    assert!(!lines.contains("attempt ended"), "{lines}");
    let outline = viewer.presenter.outline();
    assert!(outline.contains(&Call::Began(2)), "{outline:?}");
}

/// The on-link rule, through the session: an address the host offers that no interface of
/// this computer reaches directly is not sent to, and no offer is made for it, which would
/// spend one of the host's. Once an interface reaches it, the session presents.
#[test]
fn no_offer_is_made_while_no_listed_address_is_on_link() {
    let host = Host::start(HostOptions {
        list: vec![host::wired()],
        ..HostOptions::default()
    });
    let viewer = Viewer::join_with(&host, false);
    wait_for("the reason in the log", || {
        let lines = viewer.lines().join("\n");
        lines.contains("no offered address can be used from this network")
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(host.seen.offers().len(), 0);
    assert_eq!(viewer.session.state(), SessionState::Connecting);
    viewer.shell.has_interface.store(true, Ordering::Release);
    viewer.seen.wait_for_state(SessionState::Presenting);
    assert_eq!(host.seen.offers().len(), 1);
}

#[test]
fn empty_path_list_is_logged_distinctly_from_unusable_addresses() {
    let host = Host::start(HostOptions {
        list: Vec::new(),
        ..HostOptions::default()
    });
    let viewer = Viewer::join_with(&host, true);
    wait_for("the empty path list notice", || {
        viewer
            .lines()
            .iter()
            .any(|line| line == "path: host offered empty path list")
    });
    let lines = viewer.lines().join("\n");
    assert!(
        !lines.contains("no offered address can be used from this network"),
        "{lines}"
    );
    assert_eq!(host.seen.offers().len(), 0);
    host.send(Command::List(vec![host::wired()]));
    viewer.seen.wait_for_state(SessionState::Presenting);
}

#[test]
fn unanswered_udp_hello_is_logged_without_addresses() {
    let host = Host::start(HostOptions {
        drops_udp_hello: true,
        ..HostOptions::default()
    });
    let viewer = Viewer::join_with(&host, true);
    wait_for("the unanswered UDP HELLO notice", || {
        viewer
            .lines()
            .iter()
            .any(|line| line == "path: UDP HELLO unanswered")
    });
    let path_lines: Vec<String> = viewer
        .lines()
        .into_iter()
        .filter(|line| line.starts_with("path: "))
        .collect();
    assert!(
        path_lines
            .iter()
            .any(|line| line == "path: UDP HELLO unanswered"),
        "{path_lines:?}"
    );
    assert!(
        path_lines
            .iter()
            .all(|line| !line.contains("127.0.0.1") && !line.contains("::1")),
        "{path_lines:?}"
    );
}

/// The watchdog: a presenter that stops answering holds the attempt's receive thread, so
/// the endpoint cannot notice anything itself. After 3 s the core ends the attempt as
/// `no_video`, and a presenter that answers again gets the next one.
#[test]
fn a_presenter_that_stops_answering_has_its_attempt_ended_as_no_video() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(SessionState::Presenting);
    let held_at = Instant::now();
    viewer
        .presenter
        .behaviour
        .store(HOLDS_THE_FRAME, Ordering::Release);
    let reason = AttemptReason::NoVideo;
    viewer
        .seen
        .wait_for_state(SessionState::Recovering { reason });
    assert!(held_at.elapsed() >= Duration::from_millis(2700));
    assert_eq!(
        viewer.session.told().as_deref(),
        Some("The network is losing too many packets.")
    );
    viewer
        .presenter
        .behaviour
        .store(PRESENTS, Ordering::Release);
    viewer.presenter.release();
    wait_for("the next attempt presenting", || {
        viewer.seen.states().last() == Some(&SessionState::Presenting)
            && viewer
                .presenter
                .calls()
                .iter()
                .any(|call| matches!(call, Call::Presenting(attempt) if *attempt >= 2))
    });
}

/// The session's own thread never waits for a presenter: one that holds a frame call for
/// good holds that attempt's receive thread and the sink with it, and the session still
/// goes on to the next attempt, ends when it is closed and says so to the host.
#[test]
fn a_session_ends_when_closed_while_its_presenter_holds_a_frame() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(SessionState::Presenting);
    viewer
        .presenter
        .behaviour
        .store(HOLDS_THE_FRAME, Ordering::Release);
    let reason = AttemptReason::NoVideo;
    viewer
        .seen
        .wait_for_state(SessionState::Recovering { reason });
    wait_for("the next attempt's offer", || host.seen.offers().len() >= 2);
    viewer.session.close();
    viewer.seen.wait_for_state(SessionState::Ended {
        reason: EndedReason::Closed,
    });
    wait_for("the host's clean end", || host.seen.has_ended_cleanly());
}

/// `rdx-session` repeats three RDXI constants because `rdx-input` has no dependencies: the
/// prefix, the grant's kind and the viewport's. A real session is asked with the bytes
/// `rdx-input` makes: it carries a viewport as `control` once `viewport` was settled, and
/// refuses a grant on either lane from either end.
#[test]
fn the_session_carries_the_viewport_and_refuses_the_grant_that_rdx_input_encodes() {
    let host = Host::start(HostOptions {
        tries_a_grant: true,
        ..HostOptions::default()
    });
    let root = Root::new("constants");
    pair(&root, host.route);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let until = tokio::time::Instant::now() + Duration::from_secs(20);
        let channel = ExperimentalStoreChannel::Development;
        let helper = ExperimentalLanHelper::open(root.0.clone(), channel, until)
            .await
            .unwrap();
        let saved = helper.saved_pairings(until).await.unwrap();
        let sharing = rdx_session::peer_name::Sharing::Withhold;
        let request = rdx_session::DesktopRequest {
            transport: rdx_session::Transport::Direct,
            features: rdx_session::Features::new(vec!["viewport".into()]).unwrap(),
        };
        let mut session = helper
            .connect_desktop_with(
                saved[0].handle(),
                host.route,
                None,
                &sharing,
                request,
                until,
            )
            .await
            .unwrap();
        let grant = host::a_grant();
        let invalid = Err(rdx_session::Error::InvalidProtocol);
        assert_eq!(session.enqueue_control(&grant).map(drop), invalid);
        assert_eq!(session.enqueue_direct(&grant).map(drop), invalid);
        let viewport = rdx_input::viewport::encode(Viewport::Native);
        let mut receipt = session.enqueue_control(&viewport).unwrap().unwrap();
        while receipt.try_complete().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        wait_for("the host's own try", || host.seen.grant_refusal().is_some());
        assert_eq!(host.seen.grant_refusal(), Some(true));
        wait_for("the viewport at the host", || {
            host.seen.viewports() == [Viewport::Native]
        });
        let _ = session.close().await;
    });
}

/// A local Tailscale that gives no answer, or the status it was made with, and counts how
/// often it was asked.
struct Silent(AtomicU32, Result<&'static str, NoAnswer>);

impl Default for Silent {
    fn default() -> Self {
        Self(AtomicU32::new(0), Err(NoAnswer::DaemonUnavailable))
    }
}

impl LocalTailscale for Silent {
    fn status(&self, _peers: Peers) -> Asked<'_, Answer> {
        self.0.fetch_add(1, Ordering::AcqRel);
        let status = self
            .1
            .and_then(|status| Answer::new(status.as_bytes().to_vec()));
        Box::pin(async move { status })
    }
    fn whois(&self, _proto: rdx_session::Proto, _about: rdx_session::Subject) -> Asked<'_, Answer> {
        self.0.fetch_add(1, Ordering::AcqRel);
        Box::pin(async { Err(NoAnswer::DaemonUnavailable) })
    }
    fn path<'a>(&'a self, _node: &'a NodeId) -> Asked<'a, PeerPath> {
        Box::pin(async { Err(NoAnswer::DaemonUnavailable) })
    }
    fn changes(&self) -> Changes {
        Changes::none()
    }
}

/// `start_with_tailscale` asks the Tailscale it was handed, and a Tailscale that cannot be
/// asked is said as that: a device's name is looked up in its status. A Tailscale that gave
/// no answer may give one a moment later, so the join is made again, and each join asks
/// anew.
#[test]
fn a_tailscale_join_asks_the_tailscale_it_was_handed_again_for_each_join() {
    let tailscale = Arc::new(Silent::default());
    let seen = Arc::new(Seen::default());
    let shell = Arc::new(Shell {
        root: String::new(),
        lines: Arc::default(),
        has_interface: AtomicBool::new(true),
        observation: None,
        clipboard: None,
        settings: None,
        is_metered: AtomicBool::new(false),
    });
    let target = Target::Tailscale {
        device: "a-device".into(),
    };
    let options = StartOptions::default();
    let session = crate::start_with_tailscale(
        target,
        options.clone(),
        shell,
        seen.clone(),
        tailscale.clone(),
    )
    .unwrap();
    wait_for("the third join's question", || {
        tailscale.0.load(Ordering::Acquire) >= 3
    });
    assert_eq!(session.state(), SessionState::Connecting);
    assert_eq!(session.retrying(), Some(FailReason::TailscaleUnavailable));
    assert_eq!(
        session.told().as_deref(),
        Some("This computer's Tailscale could not be asked. Trying again.")
    );
    session.close();
    seen.wait_for_state(SessionState::Ended {
        reason: EndedReason::Closed,
    });

    let nothing = Target::Tailscale {
        device: "  ".into(),
    };
    let shell = Arc::new(Shell {
        root: String::new(),
        lines: Arc::default(),
        has_interface: AtomicBool::new(true),
        observation: None,
        clipboard: None,
        settings: None,
        is_metered: AtomicBool::new(false),
    });
    let refused = crate::start_with_tailscale(nothing, options, shell, seen, tailscale);
    assert_eq!(refused.err(), Some(StartError::InvalidTarget));
}

/// A shell with no store, whose one interface is loopback.
fn storeless_shell() -> Arc<Shell> {
    Arc::new(Shell {
        root: String::new(),
        lines: Arc::default(),
        has_interface: AtomicBool::new(true),
        observation: None,
        clipboard: None,
        settings: None,
        is_metered: AtomicBool::new(false),
    })
}

/// A host key as an invitation pins it: an Ed25519 SubjectPublicKeyInfo.
fn pinned_host_key() -> [u8; 44] {
    let mut host_key = [0; 44];
    host_key[..12].copy_from_slice(&[
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ]);
    host_key
}

/// What a pinned join told the Rust that started it, each with how many states the shell
/// had been told by then.
struct Joins {
    seen: Arc<Seen>,
    told: Mutex<Vec<(Option<JoinError>, usize)>>,
}

impl Joins {
    fn new(seen: &Arc<Seen>) -> Arc<Self> {
        let seen = seen.clone();
        Arc::new(Self {
            seen,
            told: Mutex::default(),
        })
    }

    fn told(&self) -> Vec<(Option<JoinError>, usize)> {
        self.told.lock().unwrap().clone()
    }
}

impl PinnedJoinEvents for Joins {
    fn admitted(&self) {
        let states = self.seen.states().len();
        self.told.lock().unwrap().push((None, states));
    }
    fn refused(&self, error: JoinError) {
        let states = self.seen.states().len();
        self.told.lock().unwrap().push((Some(error), states));
    }
}

/// A pinned join is judged by the session crate's rule for its route before anything is
/// dialed, asks no Tailscale, and fails at once: a loopback route is no Tailscale address on
/// the RDX port. The Rust that started it is told the session crate's own error, before the
/// state it leads to, since the state's reason does not tell it from another key. A key that
/// is no Ed25519 key starts no session.
#[test]
fn a_pinned_join_dials_only_a_tailscale_route_and_needs_an_ed25519_key() {
    let mut host_key = pinned_host_key();
    let route = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), rdx_protocol::PUBLIC_PORT);
    let seen = Arc::new(Seen::default());
    let joins = Joins::new(&seen);
    let target = TailscalePinned { route, host_key };
    let options = StartOptions::default();
    let session = ViewerSession::start_pinned(
        target,
        options.clone(),
        storeless_shell(),
        seen.clone(),
        joins.clone(),
    )
    .unwrap();
    let refused = SessionState::Failed {
        reason: FailReason::Unauthorized,
    };
    wait_for("the pinned join's end", || seen.states().last().is_some());
    assert_eq!(seen.states(), [refused]);
    assert_eq!(joins.told(), [(Some(JoinError::Unauthorized), 0)]);
    assert_eq!(session.retrying(), None);

    host_key[0] ^= 1;
    let target = TailscalePinned { route, host_key };
    let started = ViewerSession::start_pinned(target, options, storeless_shell(), seen, joins);
    assert_eq!(started.err(), Some(StartError::InvalidTarget));
}

/// Whether a shell's `local_interfaces` was asked, and whether it may answer yet.
#[derive(Default)]
struct Gate {
    /// (asked, let go)
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}

/// Lets the shell's call answer when the test ends, however it ends.
struct LetGo(Arc<Gate>);

impl Drop for LetGo {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().1 = true;
        self.0.changed.notify_all();
    }
}

/// A shell whose `local_interfaces` takes as long as the test says, as a platform's reading
/// of its interfaces may. The other calls are the shell's own.
struct Stalled {
    shell: Arc<Shell>,
    gate: Arc<Gate>,
}

impl PlatformServices for Stalled {
    fn pairing_store_root(&self) -> String {
        self.shell.pairing_store_root()
    }
    fn device_name(&self) -> String {
        self.shell.device_name()
    }
    fn network_path(&self) -> NetworkPath {
        self.shell.network_path()
    }
    fn local_interfaces(&self) -> Vec<LocalInterface> {
        let mut state = self.gate.state.lock().unwrap();
        state.0 = true;
        self.gate.changed.notify_all();
        let _let_go = self
            .gate
            .changed
            .wait_while(state, |(_, is_let_go)| !*is_let_go)
            .unwrap();
        self.shell.local_interfaces()
    }
    fn route_interface(&self, destination: IpAddr) -> Option<u32> {
        self.shell.route_interface(destination)
    }
    fn log_sink(&self) -> Arc<dyn LogSink> {
        self.shell.log_sink()
    }
    fn observation_directory(&self) -> Option<String> {
        self.shell.observation_directory()
    }
    fn clipboard(&self) -> Option<Arc<dyn PlatformClipboard>> {
        self.shell.clipboard()
    }
    fn settings_root(&self) -> Option<String> {
        self.shell.settings_root()
    }
}

/// A shell's `local_interfaces` may block, so a pinned join asks it away from the session's
/// own thread: a session closed while the join waits for the answer ends at once, and does
/// not wait for the shell.
#[test]
fn a_pinned_join_that_waits_for_the_interfaces_ends_when_the_session_is_closed() {
    let gate = Arc::new(Gate::default());
    let _let_go = LetGo(gate.clone());
    let services = Arc::new(Stalled {
        shell: storeless_shell(),
        gate: gate.clone(),
    });
    let route = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), rdx_protocol::PUBLIC_PORT);
    let target = TailscalePinned {
        route,
        host_key: pinned_host_key(),
    };
    let seen = Arc::new(Seen::default());
    let joins = Joins::new(&seen);
    let session = ViewerSession::start_pinned(
        target,
        StartOptions::default(),
        services,
        seen.clone(),
        joins,
    )
    .unwrap();
    wait_for("the question of the interfaces", || {
        gate.state.lock().unwrap().0
    });
    session.close();
    seen.wait_for_state(SessionState::Ended {
        reason: EndedReason::Closed,
    });
}

/// A Tailscale that answers is not asked again, whatever it answers: a status that says it
/// is stopped, the status of one that is signed out (which has neither the tailnet nor this
/// device's own entry, and so cannot be read) and a reply too large to be an answer each
/// fail the session at once, after the one question, with what the person can do about it.
#[test]
fn a_tailscale_that_answers_it_is_not_running_fails_the_join_at_once() {
    let stopped = r#"{"BackendState":"Stopped","CurrentTailnet":{"MagicDNSSuffix":"example.ts.net"},
        "Self":{"ID":"self-node","UserID":7,"DNSName":"local.example.ts.net.","TailscaleIPs":["192.0.2.1"]},
        "Peer":{}}"#;
    let signed_out = r#"{"BackendState":"NeedsLogin"}"#;
    let answers = [
        ("stopped", Ok(stopped)),
        ("signed out", Ok(signed_out)),
        ("too large", Err(NoAnswer::LimitExceeded)),
    ];
    for (what, answer) in answers {
        let tailscale = Arc::new(Silent(AtomicU32::new(0), answer));
        let seen = Arc::new(Seen::default());
        let shell = Arc::new(Shell {
            root: String::new(),
            lines: Arc::default(),
            has_interface: AtomicBool::new(true),
            observation: None,
            clipboard: None,
            settings: None,
            is_metered: AtomicBool::new(false),
        });
        let target = Target::Tailscale {
            device: "a-device".into(),
        };
        let options = StartOptions::default();
        let session =
            crate::start_with_tailscale(target, options, shell, seen.clone(), tailscale.clone())
                .unwrap();
        let not_running = SessionState::Failed {
            reason: FailReason::TailscaleNotRunning,
        };
        wait_for(what, || seen.states().last().is_some());
        assert_eq!(seen.states(), [not_running], "{what}");
        assert_eq!(
            session.told().as_deref(),
            Some(
                "Tailscale is not running or not signed in on this computer, or its status \
                 could not be read. Start Tailscale and sign in."
            ),
            "{what}"
        );
        // The first wait before a join that is made again is 150 ms.
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(tailscale.0.load(Ordering::Acquire), 1, "{what}");
        // No saved key refused the host, so the card's way to clear one clears none.
        let forgetting = session.forget_host_key();
        assert!(
            matches!(forgetting, HostKeyForgetting::NotCleared { .. }),
            "{what}: {forgetting:?}"
        );
    }
}

/// A session's handle on its way to another thread.
struct Handle(*mut RdxViewerSession);

// SAFETY: the handle stands for a reference to a session, which any thread may use.
unsafe impl Send for Handle {}

/// A panic on the session's own thread, here from a shell's callback while a presenter is
/// attached and frames flow, is the session's failure and nobody's wait: the shell is told
/// `Internal`, and the presenter can be detached. The running endpoint must not be let go of
/// under a lock that its own receive thread asks for on its way out.
#[test]
fn a_panic_on_the_sessions_thread_fails_the_session_and_lets_its_presenter_go() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(SessionState::Presenting);
    viewer
        .presenter
        .behaviour
        .store(TAKES_ITS_TIME, Ordering::Release);
    std::thread::sleep(Duration::from_millis(100));
    viewer.seen.panics_on_stats.store(true, Ordering::Release);
    let failed = SessionState::Failed {
        reason: FailReason::Internal,
    };
    let until = Instant::now() + Duration::from_secs(10);
    while !viewer.seen.states().contains(&failed) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    let is_failed = viewer.seen.states().contains(&failed);
    let (detached, detach) = std::sync::mpsc::channel();
    let handle = Handle(viewer.handle);
    std::thread::spawn(move || {
        let handle = handle;
        // SAFETY: the viewer's own handle, which it releases only after this test.
        unsafe { rdx_viewer_session_detach_frame_sink(handle.0) };
        let _ = detached.send(());
    });
    let is_detached = detach.recv_timeout(Duration::from_secs(5)).is_ok();
    if !(is_failed && is_detached) {
        // Threads that wait for each other would hold this one too, in the viewer's drop.
        std::mem::forget(viewer);
        panic!("Internal reported: {is_failed}, detach returned: {is_detached}");
    }
    assert_eq!(viewer.session.state(), failed);
}
