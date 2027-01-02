//! A session window: one session in one GTK window, its picture in a GL area, the session's
//! toolbar (the pill, [`super::pill`]) at the top, and the core's card, toasts and statistics
//! over the picture. What they show comes from `rdx_app_chrome::model::SessionModel`, which the
//! Windows app draws too.
//!
//! Everything here runs on GTK's thread. The session's events and the decoder's pictures come
//! through the window's mailbox ([`super::inbox`]); input goes straight to the core, which
//! coalesces moves and wheel steps itself.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::rc::{Rc, Weak};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use gtk::prelude::*;
use gtk::{gdk, glib, graphene};
use rdx_app_chrome::displays::DisplayVoice;
use rdx_app_chrome::model::{
    switch_to_auto, toast_choice, toast_text, volume_gain, CardContext, MicInputDevice, PillKind,
    Popover, QualityField, RowAction, ScaleMode, SessionModel, ToastChoice, VideoHealth,
};
use rdx_app_chrome::send_keys::{self, KeyEvent as SendKey, LatchedKeys, Transition};
use rdx_app_chrome::settings::{self, SettingsChange};
use rdx_input::viewer::{WheelAccumulator, WheelUnit};
use rdx_viewer_core::facade::{
    clipboard_notice, decodable_codec, display_words, AgentPill, AppWindow, AppWindowPhase,
    AudioOutputState, Button, CardAction, ClipboardEvent, CursorEvent, CursorMode, CursorShape,
    DisplayError, FailReason, HostKeyForgetting, InputState, KeyTransition, MicInputError, MicMode,
    MicUiState, NoticeScope, PlatformServices, QualityNotice, QualitySettings, SessionEvents,
    SessionState, ShortcutKeys, StartOptions, Target, VideoCodec, ViewerSession,
};
use rdx_viewer_core::frame_sink::{
    now_us, rdx_viewer_session_attach_frame_sink, rdx_viewer_session_detach_frame_sink,
    rdx_viewer_session_release_presenter_port, RdxViewerSession,
};

use super::dl::Library;
use super::inbox::{self, Mailbox, Message, MicReports, Reports};
use super::mic::{self, MicCapture};
use super::pill::{Choice, Pill};
use super::presenter::Renderer;
use super::sink::FrameSink;
use super::sound::SoundOutput;
use crate::audio::{reconcile_selected_source, CaptureSlot, InputSource, LinuxAecDecision};
use crate::closing::{CloseStep, Closing};
use crate::decode::VideoDecoder;
use crate::keys::{
    evdev_code, ChordModifiers, DisplayChord as KeyDisplayChord, InputFocus, KeyAction, KeyTracker,
    KEY_M,
};
use crate::pill_rules::{
    level_to_percent, LinuxMicChordAction, LinuxMicChordController, LinuxMicMode,
};
use crate::pointer::{
    cursor_shown, place, scale_cursor_rgba, wheel_pixels, wire_point, Buttons, CursorShown,
    MouseButton, PictureScale, Rect,
};
use crate::present_log::{Drawn, PresentLog, Timings};

/// How often a closing window looks whether the core reported the end.
const CLOSE_POLL: Duration = Duration::from_millis(100);
/// When the card of a reconnecting session is looked at again: its sentence shows after 2 s.
const RECOVERING_SENTENCE_AFTER: Duration = Duration::from_millis(2_050);
/// What the card says where the window has no OpenGL to draw with.
const NO_DRAWING: &str = "This window cannot draw the picture: OpenGL could not be started.";
/// The pill shows while the pointer is this close to the top edge, in points.
const PILL_EDGE: f64 = 8.0;
/// How long the pill stays once the pointer left it.
const PILL_HIDE_AFTER: Duration = Duration::from_millis(1_500);
/// How long a display or clipboard sentence's toast stays.
const TOAST_FOR: Duration = Duration::from_secs(6);
/// How long "Copied" replaces "Copy Diagnostics" in the statistics overlay.
const COPIED_FLASH: Duration = Duration::from_millis(1_500);
/// Poll interval for the live microphone input meter while the Microphone popover is open.
const MIC_METER_POLL: Duration = Duration::from_millis(50);
/// Poll interval while waiting for a retiring capture worker to release the SPSC mic port.
const MIC_RETIRE_POLL: Duration = Duration::from_millis(15);
/// The chrome's look: neutral surfaces, colour only where it says something. A pill's
/// popovers take the theme's colours, so their buttons do not keep the pill's light text.
const CARD_STYLE: &str = "@keyframes rdx-mic-pulse { 0% { opacity: 1.0; } 50% { opacity: 0.42; } 100% { opacity: 1.0; } } \
    .rdx-card, .rdx-pill, .rdx-toast, .rdx-stats, .rdx-hint { \
    background-color: rgba(11, 11, 11, 0.92); color: #F2F2F0; border-radius: 10px; } \
    .rdx-pill { border-radius: 9999px; padding: 3px 8px; } \
    .rdx-pill button, .rdx-pill popover contents, .rdx-card button, .rdx-toast button, .rdx-stats button { border-radius: 6px; box-shadow: none; } \
    .rdx-card { padding: 16px 20px; } \
    .rdx-card .title { font-weight: 600; } \
    .rdx-pill button { color: #F2F2F0; min-height: 28px; min-width: 28px; } \
    .rdx-pill button:hover { background-color: rgba(255, 255, 255, 0.12); } \
    .rdx-pill button.rdx-amber { color: #F2B24F; } \
    .rdx-pill button.rdx-agent.rdx-amber { background-color: rgba(242, 178, 79, 0.22); } \
    .rdx-pill button.rdx-live { color: #FF6A4D; } \
    .rdx-pill popover button { color: inherit; } \
    .rdx-mic-indicator { background-color: #FF6A4D; min-width: 10px; min-height: 10px; border-radius: 9999px; animation: rdx-mic-pulse 1.6s ease-in-out infinite; } \
    .rdx-mic-meter trough { min-height: 6px; } \
    .rdx-hint { padding: 4px 10px; font-size: smaller; } \
    .rdx-toast { padding: 8px 12px; } \
    .rdx-toast-dot { color: #FF9F0A; font-size: 10px; } \
    .rdx-stats { padding: 8px 10px; } \
    .rdx-stats-rows { font-family: monospace; font-size: smaller; } \
    .rdx-stats-copy { margin-top: 4px; color: #F2F2F0; font-size: smaller; }";

/// What a window tells the app.
pub trait Hooks {
    /// The window is gone.
    fn closed(&self, closed: Closed);
    /// Whether its session runs may have changed.
    fn changed(&self);
    /// The card's Try Again: a fresh window takes this one's place and starts its session
    /// again.
    fn retry(&self, window: u64);
    fn agent(&self, _owner_window: u64) -> Option<AgentPill> {
        None
    }
    fn agent_control(&self, _owner_window: u64, _shown: AgentPill) {}
    fn mark_local_input(&self, _owner_window: u64) {}
}

pub struct Closed {
    /// The number the owner gave the window, unless the owner or the app ended it: then the
    /// owner needs no notice.
    pub owner_window: Option<u64>,
    /// The session did not report its end within the bound.
    pub is_timed_out: bool,
}

pub struct Options {
    /// What the card's sentences and retries call the host. It is not the title.
    pub name: String,
    /// What the title bar says ([`session_title`](rdx_app_chrome::words::session_title)).
    pub title: String,
    /// The content size in points.
    pub content: (u32, u32),
    pub cursor_mode: CursorMode,
    pub is_modifier_swap_on: bool,
    pub is_media_inside_tailscale: bool,
    pub prints_stats: bool,
    /// The device as typed, for the command a card's sentence names; empty where there is none.
    pub display_target: String,
    pub owner_window: Option<u64>,
    pub hooks: Weak<dyn Hooks>,
    /// Where the viewer's settings are saved; None saves nothing.
    pub settings_root: Option<String>,
    pub is_showing_statistics: bool,
    pub frame_rate_cap: u8,
    pub codec: Option<VideoCodec>,
    pub has_clipboard_service: bool,
    /// While fullscreen and holding input, the desktop's own shortcuts go to the host.
    pub is_system_shortcuts_on: bool,
    /// Whether the saved session window preference opens fullscreen.
    pub is_opening_fullscreen: bool,
}

/// What a window started by this app needs to start its session again.
#[derive(Clone)]
pub struct Retry {
    pub target: Target,
    pub options: StartOptions,
}

/// The state card: a title, a sentence and the buttons the model gives.
struct Card {
    root: gtk::Box,
    title: gtk::Label,
    sentence: gtk::Label,
    buttons: gtk::Box,
    /// The buttons shown, so they are made again only when they change.
    shown: RefCell<Vec<(CardAction, String)>>,
}

/// The statistics overlay at the top right: tabular rows plus a Copy Diagnostics button.
struct StatsPanel {
    root: gtk::Box,
    rows: gtk::Label,
    copy: gtk::Button,
    copied_serial: Cell<u64>,
}

/// The toast at the top centre: an amber dot, a sentence, its actions and hover-pause state.
struct Toast {
    root: gtk::Box,
    message: gtk::Label,
    actions: gtk::Box,
    /// Counts toasts, so an expiry ends only its own.
    serial: Cell<u64>,
    is_hovered: Rc<Cell<bool>>,
    pending_expiry: Rc<Cell<bool>>,
}

/// The session and the presenter's port it holds, while the window has one.
#[derive(Default)]
struct Live {
    session: Option<Arc<ViewerSession>>,
    port: Option<u64>,
}

struct View {
    renderer: Option<Renderer>,
    /// The size of the picture drawn last.
    picture: Option<(u32, u32)>,
    /// The GL area in device pixels, as its last resize said.
    device_size: Option<(i32, i32)>,
    state: SessionState,
    state_since_us: i64,
    input: Option<InputState>,
    has_cursor_feature: bool,
    keys: KeyTracker,
    focus: InputFocus,
    buttons: Buttons,
    wheel: WheelAccumulator,
    /// Where the pointer is over the GL area, in its own pixels.
    pointer: Option<(f64, f64)>,
    cursors: HashMap<u32, gdk::Cursor>,
    /// The host's shape shown last; None for its arrow.
    current_cursor: Option<u32>,
    shown_cursor: Option<CursorShown>,
    present: PresentLog,
    is_ticking: bool,
    closing: Closing,
    /// A sentence that takes the core's place on the card.
    refusal: Option<&'static str>,
    is_replaced: bool,
    is_finished: bool,
}

pub struct SessionWindow {
    mailbox: Arc<Mailbox>,
    options: Options,
    window: gtk::Window,
    area: gtk::GLArea,
    sink: RefCell<Option<FrameSink>>,
    live: RefCell<Live>,
    view: RefCell<View>,
    /// The window's own handlers hold it weakly: this is how they find it.
    me: RefCell<Weak<SessionWindow>>,
    close_timer: Cell<bool>,
    /// The session's sound output, once the host settled `audio`.
    sound: RefCell<Option<SoundOutput>>,
    has_started_sound: Cell<bool>,
    /// Active Linux `libpulse.so.0` microphone capture and retired-worker handoff slot.
    mic: RefCell<CaptureSlot<MicCapture>>,
    /// Non-monitor PulseAudio/PipeWire sources with `echo_cancel` metadata.
    mic_sources: RefCell<Vec<InputSource>>,
    /// Local Toggle / Hold-to-Talk state machine for `ShortcutKeys + M`.
    mic_chord: RefCell<LinuxMicChordController>,
    /// True while the 50 ms live meter timer is running for an open Microphone popover.
    mic_meter_timer: Cell<bool>,
    /// True while polling a retiring capture worker before starting its replacement.
    mic_retire_timer: Cell<bool>,
    model: RefCell<SessionModel>,
    overlay: gtk::Overlay,
    pill: Rc<Pill>,
    stats: StatsPanel,
    toast: Toast,
    card_view: Card,
    latch: RefCell<LatchedKeys>,
    notice: Cell<Option<QualityNotice>>,
    shows_display_toast: Cell<bool>,
    display_voice: RefCell<DisplayVoice>,
    forgetting: RefCell<Option<HostKeyForgetting>>,
    is_forgetting_key: Cell<bool>,
    /// The desktop's shortcuts are held for the host (`settle_shortcuts`).
    is_holding_shortcuts: Cell<bool>,
    x11_grab: X11KeyboardGrab,
    is_app_stream: Cell<bool>,
    last_app_size: Cell<Option<(i32, i32)>>,
    /// Whether this view currently holds remote input focus, tracked synchronously so
    /// latched-modifier sends do not revoke focus while `InputState::Controlling` is in flight
    /// and keys pressed while released stay local to GTK without consuming latched modifiers.
    has_view_focus: Cell<bool>,
    is_quality_panel_told: Cell<bool>,
    is_pointer_near_pill: Cell<bool>,
    /// Pinned open by `ShortcutKeys + T`.
    is_pill_pinned: Cell<bool>,
    pill_released_input: Cell<bool>,
    pill_hide: Cell<u64>,
    /// A hide is on its way: a refresh leaves its deadline where it is.
    is_pill_hide_pending: Cell<bool>,
    retry: RefCell<Option<Retry>>,
}

struct X11GrabFns {
    gdk_xdisplay: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    gdk_xid: unsafe extern "C" fn(*mut c_void) -> libc::c_ulong,
    x_grab_keyboard: unsafe extern "C" fn(
        *mut c_void,
        libc::c_ulong,
        libc::c_int,
        libc::c_int,
        libc::c_int,
        libc::c_ulong,
    ) -> libc::c_int,
    x_ungrab_keyboard: unsafe extern "C" fn(*mut c_void, libc::c_ulong) -> libc::c_int,
    x_flush: unsafe extern "C" fn(*mut c_void) -> libc::c_int,
}

impl X11GrabFns {
    fn get() -> Option<&'static Self> {
        static FNS: OnceLock<Option<X11GrabFns>> = OnceLock::new();
        FNS.get_or_init(|| {
            let gtk_lib = Library::open("libgtk-4.so.1").ok()?;
            let x11_lib = Library::open("libX11.so.6").ok()?;
            unsafe {
                Some(X11GrabFns {
                    gdk_xdisplay: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void) -> *mut c_void,
                    >(
                        gtk_lib.address("gdk_x11_display_get_xdisplay").ok()?
                    ),
                    gdk_xid: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void) -> libc::c_ulong,
                    >(gtk_lib.address("gdk_x11_surface_get_xid").ok()?),
                    x_grab_keyboard: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(
                            *mut c_void,
                            libc::c_ulong,
                            libc::c_int,
                            libc::c_int,
                            libc::c_int,
                            libc::c_ulong,
                        ) -> libc::c_int,
                    >(x11_lib.address("XGrabKeyboard").ok()?),
                    x_ungrab_keyboard: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void, libc::c_ulong) -> libc::c_int,
                    >(
                        x11_lib.address("XUngrabKeyboard").ok()?
                    ),
                    x_flush: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void) -> libc::c_int,
                    >(x11_lib.address("XFlush").ok()?),
                })
            }
        })
        .as_ref()
    }
}

struct X11KeyboardGrab {
    display: Cell<*mut c_void>,
}

impl X11KeyboardGrab {
    fn new() -> Self {
        Self {
            display: Cell::new(ptr::null_mut()),
        }
    }

    fn is_x11_surface(surface: &gdk::Surface) -> bool {
        surface.type_().name() == "GdkX11Surface"
    }

    fn acquire(&self, surface: &gdk::Surface) -> bool {
        if !self.display.get().is_null() {
            return true;
        }
        if !Self::is_x11_surface(surface) {
            return false;
        }
        let Some(fns) = X11GrabFns::get() else {
            return false;
        };
        let display = surface.display();
        if display.type_().name() != "GdkX11Display" {
            return false;
        }
        let raw_display: *mut c_void = display.as_ptr().cast();
        let raw_surface: *mut c_void = surface.as_ptr().cast();
        let xdisplay = unsafe { (fns.gdk_xdisplay)(raw_display) };
        let xid = unsafe { (fns.gdk_xid)(raw_surface) };
        if xdisplay.is_null() || xid == 0 {
            return false;
        }
        let status = unsafe { (fns.x_grab_keyboard)(xdisplay, xid, 0, 1, 1, 0) };
        unsafe { (fns.x_flush)(xdisplay) };
        if status == 0 {
            self.display.set(xdisplay);
            true
        } else {
            false
        }
    }

    fn release(&self) {
        let xdisplay = self.display.replace(ptr::null_mut());
        if xdisplay.is_null() {
            return;
        }
        if let Some(fns) = X11GrabFns::get() {
            unsafe {
                (fns.x_ungrab_keyboard)(xdisplay, 0);
                (fns.x_flush)(xdisplay);
            }
        }
    }
}

impl Drop for X11KeyboardGrab {
    fn drop(&mut self) {
        self.release();
    }
}

fn picture_scale(mode: ScaleMode) -> PictureScale {
    match mode {
        ScaleMode::Fit => PictureScale::Fit,
        ScaleMode::ActualSize => PictureScale::ActualSize,
        ScaleMode::Fill => PictureScale::Fill,
    }
}

struct Widgets {
    window: gtk::Window,
    area: gtk::GLArea,
    overlay: gtk::Overlay,
    stats: StatsPanel,
    card: Card,
    toast: Toast,
}

/// What this window's decoders take: H.264, bit (id − 1) for each codec.
const DECODABLE_CODECS: u32 = 1 << (VideoCodec::H264.id() - 1);

fn now_ms() -> u64 {
    u64::try_from(now_us() / 1_000).unwrap_or(0)
}

fn is_over(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Failed { .. } | SessionState::Ended { .. }
    )
}

fn chord(keys: ShortcutKeys) -> ChordModifiers {
    match keys {
        ShortcutKeys::Standard => ChordModifiers::Standard,
        ShortcutKeys::ControlAlt => ChordModifiers::ControlAlt,
        ShortcutKeys::ControlShift => ChordModifiers::ControlShift,
        ShortcutKeys::AltShift => ChordModifiers::AltShift,
    }
}

fn core_button(button: MouseButton) -> Button {
    match button {
        MouseButton::Primary => Button::Primary,
        MouseButton::Secondary => Button::Secondary,
        MouseButton::Middle => Button::Middle,
        MouseButton::Back => Button::Back,
        MouseButton::Forward => Button::Forward,
    }
}

/// A host's cursor shape as GDK's cursor. None for a shape whose pixels do not fill it.
fn cursor_of(shape: &CursorShape) -> Option<gdk::Cursor> {
    let scaled = scale_cursor_rgba(
        shape.width,
        shape.height,
        shape.hotspot_x,
        shape.hotspot_y,
        shape.scale,
        &shape.rgba,
    )?;
    let stride = scaled.width as usize * 4;
    let bytes = glib::Bytes::from_owned(scaled.rgba);
    // RGBA with the alpha not multiplied in, as the core gives it.
    let texture = gdk::MemoryTexture::new(
        scaled.width as i32,
        scaled.height as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        stride,
    );
    Some(gdk::Cursor::from_texture(
        &texture,
        scaled.hotspot_x as i32,
        scaled.hotspot_y as i32,
        None,
    ))
}

fn install_card_style() {
    thread_local! {
        static IS_INSTALLED: Cell<bool> = const { Cell::new(false) };
    }
    if IS_INSTALLED.with(|is_installed| is_installed.replace(true)) {
        return;
    }
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_data(CARD_STYLE);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

impl SessionWindow {
    /// Opens the window. Without `decoder` it shows `refusal` and never takes a session.
    pub fn open(
        options: Options,
        decoder: Option<Box<dyn VideoDecoder>>,
        refusal: &'static str,
    ) -> Result<Rc<SessionWindow>, String> {
        install_card_style();
        let mailbox = Mailbox::new();
        let sink = match decoder {
            Some(decoder) => {
                let waking = Arc::clone(&mailbox);
                let sink = FrameSink::new(decoder, move || waking.post(Message::Picture))
                    .map_err(|error| format!("The decoder could not start ({}).", error.kind()))?;
                Some(sink)
            }
            None => None,
        };
        let widgets = Self::widgets(&options);
        let view = View {
            renderer: None,
            picture: None,
            device_size: None,
            state: SessionState::Connecting,
            state_since_us: now_us(),
            input: None,
            has_cursor_feature: false,
            keys: KeyTracker::default(),
            focus: InputFocus::default(),
            buttons: Buttons::default(),
            wheel: WheelAccumulator::default(),
            pointer: None,
            cursors: HashMap::new(),
            current_cursor: None,
            shown_cursor: None,
            present: PresentLog::default(),
            is_ticking: false,
            closing: Closing::default(),
            refusal: sink.is_none().then_some(refusal),
            is_replaced: false,
            is_finished: false,
        };
        let model = SessionModel {
            is_swap_on: options.is_modifier_swap_on,
            pointer_mode: options.cursor_mode,
            is_media_inside_tailscale: options.is_media_inside_tailscale,
            is_showing_statistics: options.is_showing_statistics,
            frame_rate_cap: options.frame_rate_cap,
            codec: options.codec,
            decodable_codecs: sink.as_ref().map_or(DECODABLE_CODECS, FrameSink::decoders),
            has_clipboard_service: options.has_clipboard_service,
            ..SessionModel::default()
        };
        // The pill hands its choices to the window, which it finds once the window exists.
        let found: Rc<RefCell<Weak<SessionWindow>>> = Rc::default();
        let finder = Rc::clone(&found);
        let pill = Pill::new(move |choice| {
            if let Some(me) = finder.borrow().upgrade() {
                me.pill_chose(choice);
            }
        });
        widgets.overlay.add_overlay(&pill.root);
        let opened = Rc::new(SessionWindow {
            mailbox,
            options,
            window: widgets.window,
            area: widgets.area,
            sink: RefCell::new(sink),
            live: RefCell::default(),
            view: RefCell::new(view),
            me: RefCell::default(),
            close_timer: Cell::new(false),
            sound: RefCell::new(None),
            has_started_sound: Cell::new(false),
            mic: RefCell::default(),
            mic_sources: RefCell::default(),
            mic_chord: RefCell::default(),
            mic_meter_timer: Cell::new(false),
            mic_retire_timer: Cell::new(false),
            model: RefCell::new(model),
            overlay: widgets.overlay,
            pill,
            stats: widgets.stats,
            toast: widgets.toast,
            card_view: widgets.card,
            latch: RefCell::default(),
            notice: Cell::new(None),
            shows_display_toast: Cell::new(false),
            display_voice: RefCell::default(),
            forgetting: RefCell::new(None),
            is_forgetting_key: Cell::new(false),
            is_holding_shortcuts: Cell::new(false),
            x11_grab: X11KeyboardGrab::new(),
            is_app_stream: Cell::new(false),
            last_app_size: Cell::new(None),
            has_view_focus: Cell::new(false),
            is_quality_panel_told: Cell::new(false),
            is_pointer_near_pill: Cell::new(false),
            is_pill_pinned: Cell::new(false),
            pill_released_input: Cell::new(false),
            pill_hide: Cell::new(0),
            is_pill_hide_pending: Cell::new(false),
            retry: RefCell::new(None),
        });
        *opened.me.borrow_mut() = Rc::downgrade(&opened);
        *found.borrow_mut() = Rc::downgrade(&opened);
        inbox::register(&opened);
        opened.connect();
        opened.refresh_chrome();
        opened.window.present();
        if opened.options.is_opening_fullscreen && !opened.is_app_stream.get() {
            opened.window.fullscreen();
        }
        opened.area.grab_focus();
        Ok(opened)
    }

    fn widgets(options: &Options) -> Widgets {
        let window = gtk::Window::new();
        window.set_title(Some(&options.title));
        let (width, height) = options.content;
        window.set_default_size(
            i32::try_from(width).unwrap_or(i32::MAX),
            i32::try_from(height).unwrap_or(i32::MAX),
        );
        let area = gtk::GLArea::new();
        area.set_hexpand(true);
        area.set_vexpand(true);
        area.set_focusable(true);
        area.set_auto_render(false);

        let title = gtk::Label::new(None);
        title.add_css_class("title");
        title.set_wrap(true);
        title.set_max_width_chars(48);
        title.set_justify(gtk::Justification::Center);
        let sentence = gtk::Label::new(None);
        sentence.set_wrap(true);
        sentence.set_max_width_chars(48);
        sentence.set_justify(gtk::Justification::Center);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_halign(gtk::Align::Center);
        let card_root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        card_root.set_halign(gtk::Align::Center);
        card_root.set_valign(gtk::Align::Center);
        card_root.add_css_class("rdx-card");
        card_root.append(&title);
        card_root.append(&sentence);
        card_root.append(&buttons);

        let stats_rows = gtk::Label::new(None);
        stats_rows.set_xalign(0.0);
        stats_rows.add_css_class("rdx-stats-rows");
        let stats_copy = gtk::Button::with_label(rdx_words::app::COPY_DIAGNOSTICS);
        stats_copy.add_css_class("flat");
        stats_copy.add_css_class("rdx-stats-copy");
        stats_copy.set_focus_on_click(false);
        let stats_root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        stats_root.set_halign(gtk::Align::End);
        stats_root.set_valign(gtk::Align::Start);
        stats_root.set_margin_end(10);
        stats_root.set_margin_top(48);
        stats_root.add_css_class("rdx-stats");
        stats_root.append(&stats_rows);
        stats_root.append(&stats_copy);
        stats_root.set_visible(false);

        let toast_dot = gtk::Label::new(Some("●"));
        toast_dot.add_css_class("rdx-toast-dot");
        let message = gtk::Label::new(None);
        message.set_wrap(true);
        message.set_max_width_chars(56);
        message.set_xalign(0.0);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let toast_root = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        toast_root.set_halign(gtk::Align::Center);
        toast_root.set_valign(gtk::Align::Start);
        toast_root.set_margin_top(52);
        toast_root.add_css_class("rdx-toast");
        toast_root.append(&toast_dot);
        toast_root.append(&message);
        toast_root.append(&actions);
        toast_root.set_visible(false);

        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&area));
        overlay.add_overlay(&stats_root);
        overlay.add_overlay(&card_root);
        overlay.add_overlay(&toast_root);
        window.set_child(Some(&overlay));
        Widgets {
            window,
            area,
            overlay,
            stats: StatsPanel {
                root: stats_root,
                rows: stats_rows,
                copy: stats_copy,
                copied_serial: Cell::new(0),
            },
            card: Card {
                root: card_root,
                title,
                sentence,
                buttons,
                shown: RefCell::default(),
            },
            toast: Toast {
                root: toast_root,
                message,
                actions,
                serial: Cell::new(0),
                is_hovered: Rc::new(Cell::new(false)),
                pending_expiry: Rc::new(Cell::new(false)),
            },
        }
    }

    /// Runs `call` with the window, from one of its own handlers.
    fn handler<A>(&self, call: impl Fn(&SessionWindow, A) + 'static) -> impl Fn(A) + 'static {
        let me = self.me.borrow().clone();
        move |argument| {
            if let Some(me) = me.upgrade() {
                call(&me, argument);
            }
        }
    }

    /// Like [`Self::handler`], but `call` runs later, from the main loop: a button's press
    /// may rebuild the widgets around that button.
    fn later<A: 'static>(
        &self,
        call: impl Fn(&SessionWindow, A) + 'static,
    ) -> impl Fn(A) + 'static {
        let me = self.me.borrow().clone();
        let call = Rc::new(call);
        move |argument| {
            let me = me.clone();
            let call = Rc::clone(&call);
            glib::idle_add_local_once(move || {
                if let Some(me) = me.upgrade() {
                    call(&me, argument);
                }
            });
        }
    }

    fn connect(&self) {
        let area = &self.area;
        let realized = self.handler(|me, ()| me.realized());
        area.connect_realize(move |_| realized(()));
        let unrealized = self.handler(|me, ()| me.unrealized());
        area.connect_unrealize(move |_| unrealized(()));
        let render = self.handler(|me, ()| me.render());
        area.connect_render(move |_, _| {
            render(());
            glib::Propagation::Stop
        });
        let resized = self.handler(|me, size| me.resized(size));
        area.connect_resize(move |_, width, height| resized((width, height)));
        let rescaled = self.handler(|me, ()| me.area.queue_render());
        area.connect_scale_factor_notify(move |_| rescaled(()));
        let mapped = self.handler(|me, is_mapped| me.mapped(is_mapped));
        let unmapped = self.handler(|me, is_mapped| me.mapped(is_mapped));
        area.connect_map(move |_| mapped(true));
        area.connect_unmap(move |_| unmapped(false));
        self.connect_pointer();
        self.connect_window();
    }

    fn connect_window(&self) {
        let window = &self.window;
        let close = self.handler(|me, ()| me.request_close());
        window.connect_close_request(move |_| {
            close(());
            glib::Propagation::Stop
        });
        let active = self.handler(|me, is_active| me.activity(is_active));
        window.connect_is_active_notify(move |window| active(window.is_active()));
        let monitor = self.handler(|me, monitor: gdk::Monitor| me.monitor(&monitor));
        let monitor = Rc::new(monitor);
        window.connect_realize(move |window| {
            let Some(surface) = window.surface() else {
                return;
            };
            let entered = Rc::clone(&monitor);
            surface.connect_enter_monitor(move |_, monitor| entered(monitor.clone()));
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let me = self.me.borrow().clone();
        keys.connect_key_pressed(move |_, keyval, keycode, _| match me.upgrade() {
            Some(me) => me.key(keyval, keycode, true),
            None => glib::Propagation::Proceed,
        });
        let released = self.handler(|me, key: (gdk::Key, u32)| {
            let _ = me.key(key.0, key.1, false);
        });
        keys.connect_key_released(move |_, keyval, keycode, _| released((keyval, keycode)));
        window.add_controller(keys);
        let fullscreened = self.handler(|me, is_fullscreen| me.fullscreened(is_fullscreen));
        window.connect_fullscreened_notify(move |window| fullscreened(window.is_fullscreen()));

        // The pill comes when the pointer nears the top, wherever it is over the window.
        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let moved = Rc::new(self.handler(|me, at| me.overlay_pointer(at)));
        let entered = Rc::clone(&moved);
        motion.connect_enter(move |_, x, y| entered(Some((x, y))));
        let over = Rc::clone(&moved);
        motion.connect_motion(move |_, x, y| over(Some((x, y))));
        motion.connect_leave(move |_| moved(None));
        self.overlay.add_controller(motion);

        let copy = self.handler(|me, ()| me.copy_diagnostics());
        self.stats.copy.connect_clicked(move |_| copy(()));

        let toast_motion = gtk::EventControllerMotion::new();
        let hovered_enter = Rc::clone(&self.toast.is_hovered);
        toast_motion.connect_enter(move |_, _, _| hovered_enter.set(true));
        let hovered_leave = Rc::clone(&self.toast.is_hovered);
        let pending_leave = Rc::clone(&self.toast.pending_expiry);
        let expire_on_leave = self.handler(|me, ()| {
            me.withdraw_toast();
            me.display_toast_ended();
        });
        toast_motion.connect_leave(move |_| {
            hovered_leave.set(false);
            if pending_leave.replace(false) {
                expire_on_leave(());
            }
        });
        self.toast.root.add_controller(toast_motion);
    }

    fn fullscreened(&self, is_fullscreen: bool) {
        if is_fullscreen && self.is_app_stream.get() {
            self.window.unfullscreen();
            self.model.borrow_mut().is_fullscreen = false;
            self.settle_shortcuts();
            self.refresh_chrome();
            return;
        }
        self.model.borrow_mut().is_fullscreen = is_fullscreen;
        self.settle_shortcuts();
        self.refresh_chrome();
    }

    /// Whether keyboard events belong to the remote video area rather than GTK chrome
    /// (a visible state/refusal card, an open pill popover, or a focused chrome widget).
    fn area_has_keyboard(&self, view: &View) -> bool {
        if view.refusal.is_some() || view.is_finished || is_over(view.state) {
            return false;
        }
        if self.card_view.root.is_visible() || self.pill.open_kind().is_some() {
            return false;
        }
        self.area.is_focus()
    }

    /// System shortcuts: while the window is fullscreen, active, live and controlling input
    /// on the remote video area, the compositor's own shortcuts (Super, Alt+Tab and the like)
    /// reach the host, as the Windows and Mac apps hold theirs. ViewOnly, Paused, Released,
    /// cards/popovers and ended sessions release the grab so local shortcuts keep working.
    fn settle_shortcuts(&self) {
        let wants = {
            let view = self.view.borrow();
            self.options.is_system_shortcuts_on
                && !self.is_app_stream.get()
                && self.window.is_fullscreen()
                && self.window.is_active()
                && self.area_has_keyboard(&view)
                && view.input == Some(InputState::Controlling)
                && !view.closing.is_closing()
        };
        if !wants {
            self.x11_grab.release();
        }
        if wants == self.is_holding_shortcuts.get() {
            return;
        }
        let Some(surface) = self.window.surface() else {
            self.x11_grab.release();
            self.is_holding_shortcuts.set(false);
            return;
        };
        if X11KeyboardGrab::is_x11_surface(&surface) {
            if wants {
                let grabbed = self.x11_grab.acquire(&surface);
                self.is_holding_shortcuts.set(grabbed);
            } else {
                self.x11_grab.release();
                self.is_holding_shortcuts.set(false);
            }
            return;
        }
        let Ok(toplevel) = surface.downcast::<gdk::Toplevel>() else {
            self.is_holding_shortcuts.set(false);
            return;
        };
        if wants {
            toplevel.inhibit_system_shortcuts(None::<&gdk::Event>);
        } else {
            toplevel.restore_system_shortcuts();
        }
        self.is_holding_shortcuts.set(wants);
    }

    fn connect_pointer(&self) {
        let area = &self.area;
        let motion = gtk::EventControllerMotion::new();
        let moved = Rc::new(self.handler(|me, at: (f64, f64)| me.moved(at)));
        let entered = Rc::clone(&moved);
        motion.connect_enter(move |_, x, y| entered((x, y)));
        motion.connect_motion(move |_, x, y| moved((x, y)));
        let left = self.handler(|me, ()| me.left());
        motion.connect_leave(move |_| left(()));
        area.add_controller(motion);

        // Buttons from the events themselves: a click gesture stops at a drag, and a drag's
        // release must reach the host.
        let buttons = gtk::EventControllerLegacy::new();
        let me = self.me.borrow().clone();
        buttons.connect_event(move |_, event| match me.upgrade() {
            Some(me) => me.button_event(event),
            None => glib::Propagation::Proceed,
        });
        area.add_controller(buttons);

        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
        let scrolled = self.handler(|me, delta: (f64, f64, bool)| me.scrolled(delta));
        scroll.connect_scroll(move |controller, dx, dy| {
            scrolled((dx, dy, controller.unit() == gdk::ScrollUnit::Wheel));
            glib::Propagation::Stop
        });
        area.add_controller(scroll);
    }

    pub fn number(&self) -> u64 {
        self.mailbox.window()
    }

    pub fn owner_window(&self) -> Option<u64> {
        self.options.owner_window
    }

    pub fn has_decoder(&self) -> bool {
        self.sink.borrow().is_some()
    }

    pub fn decoders(&self) -> u32 {
        self.sink
            .borrow()
            .as_ref()
            .map_or(DECODABLE_CODECS, FrameSink::decoders)
    }

    /// The events of a session started for this window.
    pub fn events(&self) -> Arc<dyn SessionEvents> {
        Reports::new(Arc::clone(&self.mailbox), self.options.prints_stats)
    }

    /// Whether the window shows a session that has not ended.
    pub fn is_running(&self) -> bool {
        let view = self.view.borrow();
        view.refusal.is_none() && !view.is_finished && !is_over(view.state)
    }

    /// The owner or the app ends this window: the owner needs no notice of it.
    pub fn mark_replaced(&self) {
        self.view.borrow_mut().is_replaced = true;
    }

    /// Starts a session to `target` in this window.
    pub fn start(
        &self,
        target: Target,
        mut options: StartOptions,
        services: Arc<dyn PlatformServices>,
    ) -> Result<(), String> {
        if let Some(refusal) = self.view.borrow().refusal {
            return Err(refusal.to_owned());
        }
        options.media_inside_tailscale |= self.options.is_media_inside_tailscale;
        if options.codec.is_none() {
            options.codec = decodable_codec(self.options.codec, self.decoders());
        }
        let session = ViewerSession::start(target, options, services, self.events())
            .map_err(|error| error.to_string())?;
        self.adopt(session)
    }

    /// Shows `session`: the decoder is attached to it, and it is told what the window knows.
    pub fn adopt(&self, session: Arc<ViewerSession>) -> Result<(), String> {
        let attached = {
            let sink = self.sink.borrow();
            let Some(sink) = sink.as_ref() else {
                session.close();
                return Err(rdx_words::app::NO_VIDEO_DECODER.to_owned());
            };
            let port = Arc::clone(&session).presenter_port();
            let handle = port as usize as *mut RdxViewerSession;
            let c_sink = sink.c_sink();
            // SAFETY: the session's own handle, and a sink that outlives its detach
            // (`finish`), never called from inside a sink call.
            if unsafe { rdx_viewer_session_attach_frame_sink(handle, &c_sink) } != 0 {
                // SAFETY: the same handle, not from inside a sink call. A handle that attached
                // nothing is only marked done with, and must be before it is released.
                unsafe { rdx_viewer_session_detach_frame_sink(handle) };
                let _ = rdx_viewer_session_release_presenter_port(handle);
                None
            } else {
                Some(port)
            }
        };
        let Some(port) = attached else {
            session.close();
            return Err("The decoder could not be attached to the session.".to_owned());
        };
        let (mode, is_swap_on) = {
            let model = self.model.borrow();
            (model.pointer_mode, model.is_swap_on)
        };
        session.cursor_mode(mode);
        session.set_modifier_swap(is_swap_on);
        self.view
            .borrow_mut()
            .keys
            .set_chord(chord(session.shortcut_keys()));
        if let Some((width, height)) = self.view.borrow().device_size {
            session.viewport(viewport_edge(width), viewport_edge(height));
        }
        if self.window.is_active() {
            self.has_view_focus.set(true);
            session.focus(true);
        }
        let is_app_stream = session.is_app_stream();
        let initial_app_window = session.app_window();
        session.watch_mic(Arc::new(MicReports(Arc::clone(&self.mailbox))));
        {
            let mut model = self.model.borrow_mut();
            model.mic_mode = session.mic_mode();
            model.mic_noise_suppression = session.is_mic_noise_suppression_enabled();
            model.set_mic_state(session.mic_state());
            model.is_app_stream = is_app_stream;
        }
        self.is_app_stream.set(is_app_stream);
        if is_app_stream && self.window.is_fullscreen() {
            self.window.unfullscreen();
        }
        *self.live.borrow_mut() = Live {
            session: Some(session),
            port: Some(port),
        };
        if let Some(info) = initial_app_window {
            self.app_window_changed(info);
        }
        self.settle_shortcuts();
        self.refresh_mic_sources_async();
        self.refresh_chrome();
        Ok(())
    }

    pub fn agent_change_notifier(&self) -> Arc<dyn Fn() + Send + Sync> {
        let mailbox = Arc::clone(&self.mailbox);
        Arc::new(move || mailbox.post(Message::AgentChanged))
    }

    pub fn agent_changed(&self) {
        let (Some(owner_window), Some(hooks)) =
            (self.options.owner_window, self.options.hooks.upgrade())
        else {
            return;
        };
        let agent = hooks.agent(owner_window);
        self.model.borrow_mut().agent = agent;
        if let Some(session) = self.session() {
            if !self.view.borrow().closing.is_closing() {
                session.focus(self.has_view_focus.get() || agent == Some(AgentPill::Controlling));
            }
        }
        self.refresh_chrome();
    }

    fn agent_control(&self) {
        let (Some(owner_window), Some(hooks), Some(shown)) = (
            self.options.owner_window,
            self.options.hooks.upgrade(),
            self.model.borrow().agent,
        ) else {
            return;
        };
        hooks.agent_control(owner_window, shown);
        self.agent_changed();
    }

    fn mark_local_input(&self) {
        if let (Some(owner_window), Some(hooks)) =
            (self.options.owner_window, self.options.hooks.upgrade())
        {
            hooks.mark_local_input(owner_window);
        }
    }

    fn app_window_changed(&self, info: AppWindow) {
        self.is_app_stream.set(true);
        self.model.borrow_mut().is_app_stream = true;
        if self.window.is_fullscreen() {
            self.window.unfullscreen();
        }
        if !info.title.is_empty() {
            self.window.set_title(Some(&info.title));
        }
        if info.phase == AppWindowPhase::Shown && info.width_pt > 0 && info.height_pt > 0 {
            let (max_w, max_h) = self
                .window
                .surface()
                .and_then(|surface| {
                    gdk::Display::default().and_then(|display| display.monitor_at_surface(&surface))
                })
                .map(|monitor| {
                    let g = monitor.geometry();
                    (g.width().max(320), g.height().max(240))
                })
                .unwrap_or((4096, 4096));
            let w = i32::from(info.width_pt).clamp(320, max_w);
            let h = i32::from(info.height_pt).clamp(240, max_h);
            if self.last_app_size.replace(Some((w, h))) != Some((w, h)) {
                self.window.set_default_size(w, h);
            }
        }
        self.settle_shortcuts();
    }

    fn session(&self) -> Option<Arc<ViewerSession>> {
        self.live.borrow().session.clone()
    }

    // Sound.

    /// Opens the session's output once the host settled `audio`, once for the session. An
    /// output that cannot start is a failed one, and the session goes on without sound.
    fn start_sound_if_settled(&self) {
        let Some(session) = self.session() else {
            return;
        };
        let state = self.view.borrow().state;
        if self.has_started_sound.get()
            || is_over(state)
            || !session.features().iter().any(|feature| feature == "audio")
        {
            return;
        }
        self.has_started_sound.set(true);
        let port = Arc::clone(&session).audio_port();
        if port == 0 {
            session.audio_output(AudioOutputState::Failed);
            return;
        }
        let mailbox = Arc::clone(&self.mailbox);
        match SoundOutput::start(port, move |state| {
            mailbox.post(Message::SoundOutput(state));
        }) {
            Ok(output) => {
                self.sound.replace(Some(output));
            }
            Err(error) => {
                super::log_error(&format!("the sound output did not start: {error}"));
                session.audio_output(AudioOutputState::Failed);
            }
        }
    }

    /// The output's thread said where it stands: the core hears it while this window still
    /// plays, and not from an output that was already stopped.
    fn sound_output_said(&self, state: AudioOutputState) {
        if self.sound.borrow().is_none() {
            return;
        }
        if let Some(session) = self.session() {
            session.audio_output(state);
        }
    }

    /// Stops the output and tells the core. The output's thread frees its stream and gives
    /// the port back by itself, so nothing here waits for the server.
    fn stop_sound(&self) {
        let Some(output) = self.sound.borrow_mut().take() else {
            return;
        };
        output.stop();
        if let Some(session) = self.session() {
            session.audio_output(AudioOutputState::Stopped);
        }
    }

    // Microphone.

    fn refresh_mic_sources_async(&self) {
        let mailbox = Arc::clone(&self.mailbox);
        let _ = std::thread::Builder::new()
            .name("rdx-mic-enum".into())
            .spawn(move || {
                let sources = mic::enumerate_sources();
                mailbox.post(Message::MicSources(sources));
            });
    }

    fn mic_state_changed(&self, state: MicUiState) {
        self.model.borrow_mut().set_mic_state(state);
        let live = !is_over(self.view.borrow().state);
        if matches!(state, MicUiState::Starting | MicUiState::Active) && live {
            self.mic.borrow_mut().set_wanted(true);
            if !self.mic.borrow().is_active() {
                self.start_mic_capture();
            }
            self.ensure_mic_meter_timer();
        } else {
            self.mic.borrow_mut().set_wanted(false);
            self.stop_mic_capture();
            self.mic_chord.borrow_mut().reset();
        }
    }

    fn mic_aec_decided(&self, generation: u64, decision: LinuxAecDecision) {
        if !self.mic.borrow().is_current(generation) {
            return;
        }
        if let Some(session) = self.session() {
            session.set_mic_software_aec(decision.software_aec);
            session.set_mic_aec_active(decision.viewer_aec_active);
        }
    }

    fn mic_error_reported(&self, generation: u64, error: MicInputError) {
        if !self.mic.borrow().is_current(generation) {
            return;
        }
        self.mic.borrow_mut().set_wanted(false);
        self.stop_mic_capture();
        self.mic_chord.borrow_mut().reset();
        if let Some(session) = self.session() {
            session.set_mic_input_error(error);
        }
    }

    fn mic_interrupted_reported(&self, generation: u64) {
        if !self.mic.borrow().is_current(generation) {
            return;
        }
        self.mic.borrow_mut().set_wanted(false);
        self.stop_mic_capture();
        self.mic_chord.borrow_mut().reset();
        if let Some(session) = self.session() {
            session.mic_interrupted();
        }
    }

    fn mic_sources_updated(&self, sources: Vec<InputSource>) {
        let devices: Vec<MicInputDevice> = sources
            .iter()
            .map(|src| MicInputDevice {
                id: src.id.clone(),
                name: src.name.clone(),
            })
            .collect();
        {
            let mut model = self.model.borrow_mut();
            model.selected_mic_device =
                reconcile_selected_source(model.selected_mic_device.as_deref(), &sources);
            model.mic_devices = devices;
        }
        *self.mic_sources.borrow_mut() = sources;
    }

    fn can_toggle_mic(state: MicUiState) -> bool {
        !matches!(
            state,
            MicUiState::Unavailable
                | MicUiState::HostOff
                | MicUiState::DriverMissing
                | MicUiState::Disallowed
        )
    }

    fn to_linux_mic_mode(mode: MicMode) -> LinuxMicMode {
        match mode {
            MicMode::Toggle => LinuxMicMode::Toggle,
            MicMode::HoldToTalk => LinuxMicMode::HoldToTalk,
        }
    }

    fn set_mic_enabled(&self, enabled: bool) {
        let Some(session) = self.session() else {
            return;
        };
        if !enabled {
            self.mic.borrow_mut().set_wanted(false);
            self.stop_mic_capture();
            self.mic_chord.borrow_mut().reset();
            session.set_mic_enabled(false);
            return;
        }
        let allowed = {
            let model = self.model.borrow();
            model.has_microphone() && Self::can_toggle_mic(model.mic)
        };
        if !allowed || is_over(self.view.borrow().state) {
            return;
        }
        // Default on Linux: enable Wave 2's in-process software AEC immediately; `MicCapture`
        // auto-bypasses it via `Message::MicAec` if an `echo_cancel` source is selected/resolved.
        let selected = self.model.borrow().selected_mic_device.clone();
        let pre_aec =
            crate::audio::decide_linux_aec(selected.as_deref(), None, &self.mic_sources.borrow());
        session.set_mic_software_aec(pre_aec.software_aec);
        session.set_mic_aec_active(pre_aec.viewer_aec_active);
        session.set_mic_enabled(true);
    }

    fn set_mic_mode(&self, mode: MicMode) {
        self.model.borrow_mut().mic_mode = mode;
        self.with_session(|session| session.set_mic_mode(mode));
        if self
            .mic_chord
            .borrow_mut()
            .on_mode_changed(Self::to_linux_mic_mode(mode))
            == Some(LinuxMicChordAction::Disable)
        {
            self.set_mic_enabled(false);
        }
    }

    fn select_mic_device(&self, device_id: Option<String>) {
        let changed = {
            let mut model = self.model.borrow_mut();
            if model.selected_mic_device == device_id {
                false
            } else {
                model.selected_mic_device = device_id;
                true
            }
        };
        let should_restart = {
            let mic = self.mic.borrow();
            mic.is_active() || mic.is_wanted()
        };
        if changed && should_restart {
            self.stop_mic_capture();
            if self.mic.borrow().is_wanted() && !is_over(self.view.borrow().state) {
                self.start_mic_capture();
            }
        }
    }

    fn mic_chord_down(&self) {
        let (allowed, mode, is_on) = {
            let model = self.model.borrow();
            (
                model.has_microphone() && Self::can_toggle_mic(model.mic),
                model.mic_mode,
                matches!(model.mic, MicUiState::Starting | MicUiState::Active),
            )
        };
        if !allowed || is_over(self.view.borrow().state) {
            return;
        }
        if let Some(action) = self
            .mic_chord
            .borrow_mut()
            .on_chord_down(Self::to_linux_mic_mode(mode), is_on)
        {
            self.set_mic_enabled(action == LinuxMicChordAction::Enable);
            self.refresh_chrome();
        }
    }

    fn mic_chord_up(&self) {
        let mode = self.model.borrow().mic_mode;
        if self
            .mic_chord
            .borrow_mut()
            .on_key_up(Self::to_linux_mic_mode(mode))
            == Some(LinuxMicChordAction::Disable)
        {
            self.set_mic_enabled(false);
            self.refresh_chrome();
        }
    }

    fn mic_focus_lost(&self) {
        if self.mic_chord.borrow_mut().on_focus_lost() == Some(LinuxMicChordAction::Disable) {
            self.set_mic_enabled(false);
            self.refresh_chrome();
        }
    }

    fn reap_retired_mic(&self) -> bool {
        let reaped = self.mic.borrow_mut().reap_retired(MicCapture::is_stopped);
        drop(reaped);
        !self.mic.borrow().has_retired()
    }

    fn poll_retired_mic(&self) -> bool {
        if !self.mic.borrow().has_retired() {
            return false;
        }
        if !self.reap_retired_mic() {
            return true;
        }
        let should_start = {
            let mic = self.mic.borrow();
            mic.is_wanted() && !mic.is_active()
        };
        if should_start && !is_over(self.view.borrow().state) && !self.view.borrow().is_finished {
            self.start_mic_capture();
        }
        self.mic.borrow().has_retired()
    }

    fn ensure_mic_retire_timer(&self) {
        if self.mic_retire_timer.get() || !self.mic.borrow().has_retired() {
            return;
        }
        self.mic_retire_timer.set(true);
        let me = self.me.borrow().clone();
        glib::timeout_add_local(MIC_RETIRE_POLL, move || {
            let Some(me) = me.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if me.view.borrow().is_finished || !me.poll_retired_mic() {
                me.mic_retire_timer.set(false);
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }

    fn start_mic_capture(&self) {
        let Some(session) = self.session() else {
            return;
        };
        if !self.reap_retired_mic() {
            self.ensure_mic_retire_timer();
            return;
        }
        let Some(generation) = self.mic.borrow_mut().begin_start() else {
            return;
        };
        let selected = self.model.borrow().selected_mic_device.clone();
        let sources = self.mic_sources.borrow().clone();
        let pre_aec = crate::audio::decide_linux_aec(selected.as_deref(), None, &sources);
        session.set_mic_software_aec(pre_aec.software_aec);
        session.set_mic_aec_active(pre_aec.viewer_aec_active);
        let port = Arc::clone(&session).mic_port_handle();
        if port == 0 {
            super::log_error("microphone capture did not start: no audio input port was free");
            self.mic.borrow_mut().abort_start();
            session.set_mic_input_error(MicInputError::NoInputDevice);
            return;
        }
        match MicCapture::start(
            generation,
            port,
            selected,
            sources,
            Arc::clone(&self.mailbox),
        ) {
            Ok(capture) => {
                self.mic.borrow_mut().finish_start(capture);
            }
            Err(error) => {
                super::log_error(&format!("microphone capture did not start: {error}"));
                self.mic.borrow_mut().abort_start();
                session.set_mic_input_error(MicInputError::NoInputDevice);
            }
        }
    }

    fn stop_mic_capture(&self) {
        let has_retired = self.mic.borrow_mut().stop(MicCapture::stop);
        if has_retired {
            self.ensure_mic_retire_timer();
        }
    }

    fn stop_mic(&self) {
        self.mic.borrow_mut().set_wanted(false);
        self.stop_mic_capture();
        self.mic_chord.borrow_mut().reset();
        self.model
            .borrow_mut()
            .set_mic_state(MicUiState::Unavailable);
    }

    fn ensure_mic_meter_timer(&self) {
        if self.mic_meter_timer.get() {
            return;
        }
        let should_run = self.pill.open_kind() == Some(Popover::Microphone)
            && matches!(
                self.model.borrow().mic,
                MicUiState::Starting | MicUiState::Active
            );
        if !should_run {
            return;
        }
        self.mic_meter_timer.set(true);
        let me = self.me.borrow().clone();
        glib::timeout_add_local(MIC_METER_POLL, move || {
            let Some(me) = me.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if me.view.borrow().is_finished
                || me.pill.open_kind() != Some(Popover::Microphone)
                || !matches!(
                    me.model.borrow().mic,
                    MicUiState::Starting | MicUiState::Active
                )
            {
                me.mic_meter_timer.set(false);
                return glib::ControlFlow::Break;
            }
            if let Some(session) = me.session() {
                let level = session.mic_level();
                let next = level_to_percent(level);
                let changed = {
                    let mut model = me.model.borrow_mut();
                    let prev = level_to_percent(model.mic_level);
                    model.mic_level = if level.is_finite() {
                        level.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    prev != next
                };
                if changed {
                    me.pill.update_mic_meter(next);
                }
            }
            glib::ControlFlow::Continue
        });
    }

    // What other threads said.

    pub fn deliver(&self) {
        let mut chrome_dirty = false;
        for message in self.mailbox.take() {
            if self.view.borrow().is_finished {
                return;
            }
            if !matches!(message, Message::Picture) {
                chrome_dirty = true;
            }
            match message {
                Message::State(state) => self.state_changed(state),
                Message::Cursor(event) => self.cursor_event(event),
                Message::Input(state) => self.input_changed(state),
                Message::Picture => {
                    let changed = self
                        .sink
                        .borrow()
                        .as_ref()
                        .and_then(FrameSink::take_decoders_changed);
                    if let Some(mask) = changed {
                        self.resync_sink_decoders(mask);
                        chrome_dirty = true;
                    }
                    self.area.queue_render();
                }
                Message::Audio => self.audio_changed(),
                Message::SoundOutput(state) => self.sound_output_said(state),
                Message::MicState(state) => self.mic_state_changed(state),
                Message::MicAec(generation, decision) => self.mic_aec_decided(generation, decision),
                Message::MicError(generation, error) => self.mic_error_reported(generation, error),
                Message::MicInterrupted(generation) => self.mic_interrupted_reported(generation),
                Message::MicSources(sources) => self.mic_sources_updated(sources),
                Message::Stats(stats) => self.model.borrow_mut().stats = Some(*stats),
                Message::Path(path) => self.model.borrow_mut().path = Some(path),
                Message::Clipboard(event) => self.clipboard_event(event),
                // The session's own status is read, not the report's: a later one may wait.
                Message::Quality => {
                    if let Some(session) = self.session() {
                        self.model.borrow_mut().quality = Some(session.quality());
                    }
                }
                Message::Notice(notice) => self.notice_changed(notice),
                Message::Displays => self.displays_changed(false),
                Message::SettingsSaved(is_saved) => {
                    self.model.borrow_mut().is_settings_unsaved = !is_saved;
                }
                Message::KeyForgetting(forgetting) => self.key_forgotten(forgetting),
                Message::AppWindow(info) => self.app_window_changed(info),
                Message::AgentChanged => self.agent_changed(),
            }
        }
        if !self.view.borrow().is_finished {
            let _ = self.poll_retired_mic();
            if chrome_dirty {
                self.refresh_chrome();
            }
        }
    }

    fn state_changed(&self, state: SessionState) {
        {
            let mut view = self.view.borrow_mut();
            if view.is_finished {
                return;
            }
            view.state = state;
            view.state_since_us = now_us();
        }
        {
            let mut model = self.model.borrow_mut();
            model.state = state;
            if is_over(state) {
                model.clipboard.session_ended();
            }
        }
        // What clearing a saved key came to belongs to the failure it was asked for.
        self.forgetting.replace(None);
        if is_over(state) {
            self.has_view_focus.set(false);
            self.settle_shortcuts();
            self.stop_mic();
            self.stop_sound();
        } else {
            self.start_sound_if_settled();
        }
        if matches!(state, SessionState::Presenting) {
            // A sentence the core said before the session presented is told now.
            self.displays_changed(false);
        }
        if matches!(state, SessionState::Recovering { .. }) {
            let refresh = self.handler(|me, ()| me.refresh_chrome());
            glib::timeout_add_local_once(RECOVERING_SENTENCE_AFTER, move || refresh(()));
        }
        self.settle_shortcuts();
        self.refresh_chrome();
        if is_over(state) {
            let step = self.view.borrow_mut().closing.session_over();
            if let Some(step) = step {
                self.run_step(step);
                return;
            }
        }
        self.hooks_changed();
    }

    /// What is known of the session once its host answered.
    fn host_answered(&self) {
        let Some(session) = self.session() else {
            return;
        };
        let features = session.features();
        let platform = session.host_platform();
        let is_this_device = session.is_this_device();
        let is_swap_offered = session.is_modifier_swap_offered();
        // The core read the saved choice as the session started: its word is what the
        // switch shows.
        let is_clipboard_syncing = session.clipboard_sync();
        let mut model = self.model.borrow_mut();
        model.features = features;
        model.host_platform = platform;
        model.is_this_device = is_this_device;
        model.is_swap_offered = is_swap_offered;
        model.is_clipboard_syncing = is_clipboard_syncing;
        model.shortcut_keys = session.shortcut_keys();
        model.is_app_stream = session.is_app_stream();
    }

    /// Updates the chrome model and re-attaches the sink when VA-API falls back to OpenH264
    /// so `rdx-viewer-core` stops offering codecs the software decoder cannot take.
    fn resync_sink_decoders(&self, mask: u32) {
        self.model.borrow_mut().decodable_codecs = mask;
        let Some(port) = self.live.borrow().port else {
            return;
        };
        let sink = self.sink.borrow();
        let Some(sink) = sink.as_ref() else {
            return;
        };
        let handle = port as usize as *mut RdxViewerSession;
        let c_sink = sink.c_sink();
        // SAFETY: the session's own handle, called on the window's thread (never inside a sink
        // call) while the sink lives.
        unsafe {
            rdx_viewer_session_detach_frame_sink(handle);
            let _ = rdx_viewer_session_attach_frame_sink(handle, &c_sink);
        }
    }

    // The chrome.

    /// Draws the card, the pill, the statistics and the window's own state as the model says.
    fn refresh_chrome(&self) {
        let is_over_now = {
            let view = self.view.borrow();
            view.refusal.is_some() || view.is_finished || is_over(view.state)
        };
        self.refresh_card();
        {
            let model = self.model.borrow();
            self.pill.refresh(&model, is_over_now);
            self.refresh_stats(&model);
        }
        self.settle_pill();
        self.settle_shortcuts();
        self.report_chrome_to_session();
    }

    /// The card: the title, sentence and buttons the model gives for the state, or the
    /// window's own refusal. Hidden while there is nothing to say.
    fn refresh_card(&self) {
        let (elapsed_us, refusal) = {
            let view = self.view.borrow();
            (now_us() - view.state_since_us, view.refusal)
        };
        let content = match refusal {
            Some(refusal) => Some((None, Some(refusal.to_owned()), vec![CardAction::Close])),
            None => {
                let reported = self.session().and_then(|session| session.told());
                let context = CardContext {
                    name: &self.options.name,
                    elapsed_ms: u64::try_from(elapsed_us / 1_000).unwrap_or(0),
                    was_inside_tailscale: self.options.is_media_inside_tailscale,
                    reported,
                    can_retry: self.retry.borrow().is_some(),
                    video: VideoHealth::Fine,
                    forgetting: self.forgetting.borrow().clone(),
                };
                self.model.borrow().card(&context).map(|card| {
                    let actions = card.buttons.iter().map(|button| button.action).collect();
                    (card.title, card.sentence, actions)
                })
            }
        };
        let card = &self.card_view;
        let was_visible = card.root.is_visible();
        let Some((title, sentence, actions)) = content else {
            card.root.set_visible(false);
            if was_visible && self.pill.open_kind().is_none() {
                self.area.grab_focus();
            }
            return;
        };
        card.title.set_text(title.as_deref().unwrap_or_default());
        card.title.set_visible(title.is_some());
        card.sentence
            .set_text(sentence.as_deref().unwrap_or_default());
        card.sentence.set_visible(sentence.is_some());
        let wanted: Vec<(CardAction, String)> = actions
            .into_iter()
            .map(|action| (action, rdx_viewer_core::facade::card_button_title(action)))
            .collect();
        if *card.shown.borrow() != wanted {
            while let Some(child) = card.buttons.first_child() {
                card.buttons.remove(&child);
            }
            for (action, title) in &wanted {
                let button = gtk::Button::with_label(title);
                let pressed = self.later(|me, action| me.card_action(action));
                let action = *action;
                button.connect_clicked(move |_| pressed(action));
                card.buttons.append(&button);
            }
            card.buttons.set_visible(!wanted.is_empty());
            *card.shown.borrow_mut() = wanted;
        }
        card.root.set_visible(true);
    }

    fn refresh_stats(&self, model: &SessionModel) {
        let rows = if model.is_showing_statistics {
            model.stat_rows()
        } else {
            Vec::new()
        };
        if rows.is_empty() {
            self.stats.root.set_visible(false);
            return;
        }
        let width = rows
            .iter()
            .map(|row| row.label.chars().count())
            .max()
            .unwrap_or(0);
        let text = rows
            .iter()
            .map(|row| format!("{:width$}  {}", row.label, row.value))
            .collect::<Vec<_>>()
            .join("\n");
        self.stats.rows.set_text(&text);
        self.stats.root.set_visible(true);
    }

    fn copy_diagnostics(&self) {
        let Some(text) = self.session().map(|session| session.diagnostics()) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        if let Some(display) = gdk::Display::default() {
            display.clipboard().set_text(&text);
            let serial = self.stats.copied_serial.get().wrapping_add(1);
            self.stats.copied_serial.set(serial);
            self.stats
                .copy
                .set_label(rdx_words::app::DIAGNOSTICS_COPIED);
            let reset = self.handler(move |me, ()| {
                if me.stats.copied_serial.get() == serial {
                    me.stats.copy.set_label(rdx_words::app::COPY_DIAGNOSTICS);
                }
            });
            glib::timeout_add_local_once(COPIED_FLASH, move || reset(()));
        }
    }

    /// The pill shows while pinned by chord, while the pointer is near it or the top edge, while
    /// a popover is open, and while the keyboard is not the host's; else it goes a moment after
    /// the pointer left.
    fn settle_pill(&self) {
        let wants = self.is_pill_pinned.get()
            || self.is_pointer_near_pill.get()
            || self.pill.open_kind().is_some()
            || self.view.borrow().input == Some(InputState::Released);
        if wants {
            // A hide on its way is cancelled.
            self.pill_hide.set(self.pill_hide.get().wrapping_add(1));
            self.is_pill_hide_pending.set(false);
            self.pill.show(true);
            return;
        }
        // Every picture and statistics refresh settles the pill again: a hide already on its
        // way keeps its deadline, or the pill would never go.
        if !self.pill.is_shown() || self.is_pill_hide_pending.get() {
            return;
        }
        let serial = self.pill_hide.get().wrapping_add(1);
        self.pill_hide.set(serial);
        self.is_pill_hide_pending.set(true);
        let hide = self.handler(move |me, ()| {
            if me.pill_hide.get() == serial {
                me.is_pill_hide_pending.set(false);
                me.pill.show(false);
                me.report_chrome_to_session();
            }
        });
        glib::timeout_add_local_once(PILL_HIDE_AFTER, move || hide(()));
    }

    fn overlay_pointer(&self, at: Option<(f64, f64)>) {
        let is_dragging = self.view.borrow().buttons.is_any_down();
        let is_near = !is_dragging
            && at.is_some_and(|(x, y)| y <= PILL_EDGE || self.pill.contains(&self.overlay, x, y));
        if self.is_pointer_near_pill.replace(is_near) != is_near {
            self.settle_pill();
            self.report_chrome_to_session();
        }
    }

    /// The core is told when the pill shows or hides, and when the quality popover opens or
    /// closes: it shows no notice while either is open.
    fn report_chrome_to_session(&self) {
        let Some(session) = self.session() else {
            return;
        };
        session.toolbar_shown(self.pill.is_shown());
        let is_open = self.pill.open_kind() == Some(Popover::Quality);
        if self.is_quality_panel_told.replace(is_open) != is_open {
            session.quality_panel(is_open);
        }
    }

    fn pill_chose(&self, choice: Choice) {
        if self.view.borrow().is_finished {
            return;
        }
        match choice {
            Choice::Press(PillKind::Fullscreen) => {
                if !self.is_app_stream.get() {
                    if self.window.is_fullscreen() {
                        self.window.unfullscreen();
                    } else {
                        self.window.fullscreen();
                    }
                }
            }
            Choice::Press(PillKind::Agent) => self.agent_control(),
            Choice::Press(PillKind::Disconnect) => self.request_close(),
            Choice::Press(_) => {}
            Choice::Row(RowAction::Slide(field), Some(value)) => self.slide(field, value),
            Choice::Row(RowAction::SlideVolume, Some(percent)) => self.set_volume(percent),
            Choice::Row(action, _) => self.row_action(action),
            Choice::Opened => {
                if self.pill.open_kind() == Some(Popover::Microphone) {
                    self.refresh_mic_sources_async();
                    self.ensure_mic_meter_timer();
                }
            }
        }
        if self.view.borrow().is_finished {
            return;
        }
        self.refresh_chrome();
        // The picture keeps the keyboard once a popover closed.
        if self.pill.open_kind().is_none() {
            self.area.grab_focus();
            self.settle_shortcuts();
        }
    }

    fn row_action(&self, action: RowAction) {
        match action {
            RowAction::None | RowAction::Slide(_) | RowAction::SlideVolume => {}
            RowAction::SetSwap(is_on) => {
                self.model.borrow_mut().is_swap_on = is_on;
                self.with_session(|session| session.set_modifier_swap(is_on));
                self.persist(SettingsChange::ModifierSwap(is_on));
            }
            RowAction::SetPointer(mode) => {
                self.model.borrow_mut().pointer_mode = mode;
                self.with_session(|session| session.cursor_mode(mode));
                self.view.borrow_mut().shown_cursor = None;
                self.apply_cursor();
                self.persist(SettingsChange::CursorMode(mode));
            }
            RowAction::SendKeys(index) => {
                let host = self.model.borrow().host_kind();
                if let Some(item) = send_keys::items(host).get(index) {
                    self.send(&send_keys::events(&item.chord), true);
                }
            }
            RowAction::SetLatched(modifier, is_on) => {
                self.latch.borrow_mut().set(modifier, is_on);
                self.sync_latched();
            }
            RowAction::SetClipboardSync(is_on) => {
                self.with_session(|session| session.set_clipboard_sync(is_on));
                self.model.borrow_mut().is_clipboard_syncing = is_on;
                self.persist(SettingsChange::ClipboardSync(is_on));
            }
            RowAction::ClipboardCancel => self.with_session(ViewerSession::clipboard_cancel),
            RowAction::ClipboardAllowAccess => {
                self.with_session(ViewerSession::clipboard_request_access);
            }
            RowAction::SetMediaInsideTailscale(is_on) => {
                // For the next connection: the session in hand keeps its route.
                self.model.borrow_mut().is_media_inside_tailscale = is_on;
                self.persist(SettingsChange::MediaInsideTailscale(is_on));
            }
            RowAction::SetStatistics(is_on) => {
                self.model.borrow_mut().is_showing_statistics = is_on;
                self.persist(SettingsChange::ShowStatistics(is_on));
            }
            RowAction::SetQuality(settings) => self.apply_quality(settings),
            RowAction::SetMuted(is_muted) => {
                self.with_session(|session| session.set_muted(is_muted));
                self.model.borrow_mut().is_muted = is_muted;
            }
            RowAction::SetMicEnabled(enabled) => self.set_mic_enabled(enabled),
            RowAction::SetMicMode(mode) => self.set_mic_mode(mode),
            RowAction::SelectMicDevice(device_id) => self.select_mic_device(device_id),
            RowAction::SetMicNoiseSuppression(enabled) => {
                self.with_session(|session| session.set_mic_noise_suppression(enabled));
                self.model.borrow_mut().mic_noise_suppression = enabled;
                self.persist(SettingsChange::MicNoiseSuppression(enabled));
            }
            RowAction::SelectDisplay(id) => self.select_display(id),
            // For the next session: the one in hand keeps what it was started with.
            RowAction::SetFrameRateCap(cap) => {
                self.model.borrow_mut().frame_rate_cap = cap;
                self.persist(SettingsChange::FrameRateCap(cap));
            }
            RowAction::SetCodec(codec) => {
                self.model.borrow_mut().codec = codec;
                self.persist(SettingsChange::Codec(codec));
            }
            RowAction::SetScaleMode(mode) => {
                self.model.borrow_mut().scale_mode = mode;
                if let Some(renderer) = self.view.borrow_mut().renderer.as_mut() {
                    renderer.set_scale_mode(picture_scale(mode));
                }
                self.area.queue_render();
                self.apply_cursor();
            }
        }
    }

    fn with_session(&self, call: impl FnOnce(&ViewerSession)) {
        if let Some(session) = self.session() {
            call(&session);
        }
    }

    /// Saves a choice on the app's settings thread. A window with nowhere to save it keeps
    /// it for its own life.
    fn persist(&self, change: SettingsChange) {
        let Some(root) = self.options.settings_root.clone() else {
            return;
        };
        let mailbox = Arc::clone(&self.mailbox);
        super::writer::on_writer(move || {
            let is_saved = settings::save(&root, change).is_some();
            mailbox.post(Message::SettingsSaved(is_saved));
        });
    }

    /// Asks the core for `settings` and shows them at once. A request the core refuses (a
    /// session that is over) changes nothing.
    fn apply_quality(&self, settings: QualitySettings) {
        if settings == self.model.borrow().settings() {
            return;
        }
        let Some(session) = self.session() else {
            return;
        };
        if session.set_quality(settings).is_ok() {
            self.model.borrow_mut().wanted = Some(settings);
        }
    }

    fn slide(&self, field: QualityField, value: u32) {
        let current = self.model.borrow().settings();
        self.apply_quality(field.apply(current, value));
    }

    /// The Sound popover's volume, in percent: the session's alone, never saved.
    fn set_volume(&self, percent: u32) {
        let gain = volume_gain(percent);
        self.with_session(|session| session.set_volume(gain));
        self.model.borrow_mut().volume = gain;
    }

    fn audio_changed(&self) {
        if let Some(session) = self.session() {
            self.model.borrow_mut().audio = session.audio_state();
        }
        self.start_sound_if_settled();
    }

    fn select_display(&self, id: u8) {
        let Some(session) = self.session() else {
            return;
        };
        // The list this was chosen from can be older than the core's: a display gone since
        // is refused, and the person is told why.
        match session.select_display(id) {
            Ok(()) => {}
            Err(DisplayError::HostUnsupported) => {
                self.show_display_toast(display_words().unsupported);
            }
            Err(DisplayError::UnknownDisplay | DisplayError::NotSelectable) => {
                self.displays_changed(true);
            }
            Err(DisplayError::NotPresenting) => {}
        }
    }

    /// The host's displays, or what the core says of them, changed: the pill follows the
    /// core's list, and a sentence the person was not shown yet is toasted.
    fn displays_changed(&self, is_refusal: bool) {
        let Some(session) = self.session() else {
            return;
        };
        self.model.borrow_mut().displays = Some(session.displays());
        // Before the session presents `told` is the state's sentence, which the card says.
        if self.view.borrow().state != SessionState::Presenting {
            return;
        }
        let fresh = self
            .display_voice
            .borrow_mut()
            .fresh(session.told(), is_refusal);
        if let Some(sentence) = fresh {
            self.show_display_toast(sentence);
        }
    }

    fn clipboard_event(&self, event: ClipboardEvent) {
        match event {
            ClipboardEvent::KeysNotice { notice } => {
                self.show_display_toast(clipboard_notice(notice));
            }
            _ => self.model.borrow_mut().clipboard.apply(event),
        }
    }

    /// Keys named by what the host sees: the modifier swap does not apply to them. Explicit
    /// Send Keys chords borrow input focus when the view does not hold it; latched modifiers
    /// during typed keys never toggle focus so focus stays active across the modifier-down and
    /// subsequent key press.
    fn send(&self, events: &[SendKey], borrow_lease: bool) {
        let Some(session) = self.session() else {
            return;
        };
        if events.is_empty() {
            return;
        }
        let borrows_lease = borrow_lease && !self.has_view_focus.get();
        if borrows_lease {
            session.focus(true);
        }
        let bypasses_swap = {
            let model = self.model.borrow();
            model.is_swap_offered && model.is_swap_on
        };
        if bypasses_swap {
            session.set_modifier_swap(false);
        }
        for event in events {
            let transition = match event.transition {
                Transition::Down => KeyTransition::Down,
                Transition::Up => KeyTransition::Up,
            };
            session.key(event.usage, transition);
        }
        if bypasses_swap {
            session.set_modifier_swap(true);
        }
        if borrows_lease {
            session.focus(false);
        }
    }

    fn sync_latched(&self) {
        let latched = self.latch.borrow().modifiers().clone();
        self.model.borrow_mut().latched = latched;
    }

    // Toasts.

    /// The core shows a poor-connection notice, or withdraws the one it showed.
    fn notice_changed(&self, notice: Option<QualityNotice>) {
        self.notice.set(notice);
        match notice.and_then(toast_text) {
            Some(text) => {
                self.shows_display_toast.set(false);
                self.show_toast(&text.message, &text.actions, None);
            }
            None if self.shows_display_toast.get() => {}
            None => self.withdraw_toast(),
        }
    }

    fn show_display_toast(&self, sentence: String) {
        self.shows_display_toast.set(true);
        self.show_toast(&sentence, &[], Some(TOAST_FOR));
    }

    /// Shows a toast with `actions` and a close button; one with `expires` goes after it.
    fn show_toast(&self, message: &str, actions: &[String], expires: Option<Duration>) {
        let toast = &self.toast;
        let serial = toast.serial.get().wrapping_add(1);
        toast.serial.set(serial);
        toast.message.set_text(message);
        while let Some(child) = toast.actions.first_child() {
            toast.actions.remove(&child);
        }
        for (index, action) in actions.iter().enumerate() {
            let button = gtk::Button::with_label(action);
            let chosen = self.later(|me, index| me.toast_action(index));
            button.connect_clicked(move |_| chosen(index));
            toast.actions.append(&button);
        }
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.add_css_class("flat");
        close.set_tooltip_text(Some(rdx_words::app::CLOSE));
        let dismissed = self.later(|me, ()| me.dismiss_toast());
        close.connect_clicked(move |_| dismissed(()));
        toast.actions.append(&close);
        toast.pending_expiry.set(false);
        toast.root.set_visible(true);
        if let Some(after) = expires {
            let expired = self.handler(move |me, ()| {
                if me.toast.serial.get() == serial {
                    if me.toast.is_hovered.get() {
                        me.toast.pending_expiry.set(true);
                    } else {
                        me.withdraw_toast();
                        me.display_toast_ended();
                    }
                }
            });
            glib::timeout_add_local_once(after, move || expired(()));
        }
    }

    fn withdraw_toast(&self) {
        self.toast
            .serial
            .set(self.toast.serial.get().wrapping_add(1));
        self.toast.pending_expiry.set(false);
        self.toast.root.set_visible(false);
    }

    /// A display or clipboard sentence's toast is gone: the poor-connection notice the core
    /// still holds, which it replaced, shows again.
    fn display_toast_ended(&self) {
        if self.shows_display_toast.replace(false) {
            self.notice_changed(self.notice.get());
        }
    }

    /// One of the toast's actions: the notice's own, which opens the quality popover (after
    /// Switch to Auto has asked the core), or not showing notices again for this host.
    fn toast_action(&self, index: usize) {
        let choice = self
            .notice
            .get()
            .and_then(|notice| toast_choice(notice, index));
        self.withdraw_toast();
        match choice {
            Some(ToastChoice::SwitchToAuto) => {
                let settings = self.model.borrow().settings();
                self.apply_quality(switch_to_auto(settings));
                self.refresh_chrome();
                self.pill.open_popover(Popover::Quality);
            }
            Some(ToastChoice::OpenSettings) => {
                self.refresh_chrome();
                self.pill.open_popover(Popover::Quality);
            }
            Some(ToastChoice::DontShowForHost) => {
                self.with_session(|session| session.dismiss_notice(NoticeScope::Host));
            }
            None => {}
        }
    }

    /// The person closed the toast: its reason is not raised again in this session.
    fn dismiss_toast(&self) {
        self.withdraw_toast();
        if self.shows_display_toast.get() {
            self.display_toast_ended();
        } else {
            self.with_session(|session| session.dismiss_notice(NoticeScope::Session));
        }
    }

    // The card's buttons.

    fn card_action(&self, action: CardAction) {
        match action {
            CardAction::Cancel | CardAction::Close => self.request_close(),
            CardAction::TryAgain => {
                if self.retry.borrow().is_some() {
                    if let Some(hooks) = self.options.hooks.upgrade() {
                        hooks.retry(self.number());
                    }
                }
            }
            CardAction::ForgetHostKey => self.forget_host_key(),
        }
    }

    /// Clears the saved key that refused the session's host, off this thread: the call may
    /// wait while another change of the file ends. A press while one runs starts no second.
    fn forget_host_key(&self) {
        let Some(session) = self.session() else {
            return;
        };
        if self.is_forgetting_key.replace(true) {
            return;
        }
        let mailbox = Arc::clone(&self.mailbox);
        let started = std::thread::Builder::new()
            .name("rdx-forget-key".into())
            .spawn(move || mailbox.post(Message::KeyForgetting(session.forget_host_key())));
        if started.is_err() {
            self.is_forgetting_key.set(false);
        }
    }

    /// What clearing the host's saved key came to, for the card of the failure it was asked
    /// for: a state that followed it has a card of its own.
    fn key_forgotten(&self, forgetting: HostKeyForgetting) {
        self.is_forgetting_key.set(false);
        let is_key_refusal = matches!(
            self.view.borrow().state,
            SessionState::Failed {
                reason: FailReason::HostKeyMismatch | FailReason::HostKeysUnreadable
            }
        );
        if is_key_refusal {
            self.forgetting.replace(Some(forgetting));
        }
    }

    /// How this window's session is started again, which a window the app started keeps.
    pub fn set_retry(&self, retry: Retry) {
        self.retry.replace(Some(retry));
    }

    pub fn retry_spec(&self) -> Option<(String, String, Retry)> {
        let retry = self.retry.borrow().clone()?;
        Some((
            self.options.name.clone(),
            self.options.display_target.clone(),
            retry,
        ))
    }

    fn input_changed(&self, state: InputState) {
        let has_cursor_feature = self
            .session()
            .is_some_and(|session| session.features().iter().any(|name| name == "cursor"));
        {
            let mut view = self.view.borrow_mut();
            view.input = Some(state);
            view.has_cursor_feature = has_cursor_feature;
            if state == InputState::Released {
                // The core put every key and button up.
                view.keys.release_all();
                view.buttons.take_all();
            }
        }
        if state == InputState::Released {
            // The core put up the latched modifiers too.
            self.latch.borrow_mut().cancel_serving();
        }
        self.model.borrow_mut().input = Some(state);
        self.settle_shortcuts();
        self.host_answered();
        self.apply_cursor();
    }

    fn cursor_event(&self, event: CursorEvent) {
        {
            let mut view = self.view.borrow_mut();
            match event {
                CursorEvent::Shape { id, shape } => {
                    match cursor_of(&shape) {
                        Some(cursor) => {
                            view.cursors.insert(id, cursor);
                        }
                        None => {
                            view.cursors.remove(&id);
                        }
                    }
                    view.current_cursor = Some(id);
                }
                CursorEvent::Show { id } => view.current_cursor = Some(id),
                CursorEvent::Default => view.current_cursor = None,
                CursorEvent::Forget { id } => {
                    view.cursors.remove(&id);
                }
            }
            // A shape changed under the same id: set it again.
            view.shown_cursor = None;
        }
        self.apply_cursor();
    }

    fn apply_cursor(&self) {
        let shown = {
            let view = self.view.borrow();
            let is_over_picture = view.pointer.is_some_and(|(x, y)| {
                self.picture_rect(&view)
                    .and_then(|rect| wire_point(rect, x, y, false))
                    .is_some()
            });
            cursor_shown(
                is_over_picture,
                view.input == Some(InputState::Controlling),
                self.model.borrow().pointer_mode == CursorMode::Local,
                view.has_cursor_feature,
                view.current_cursor,
            )
        };
        let cursor = {
            let mut view = self.view.borrow_mut();
            if view.shown_cursor == Some(shown) {
                return;
            }
            view.shown_cursor = Some(shown);
            match shown {
                CursorShown::Arrow => None,
                CursorShown::Hidden => gdk::Cursor::from_name("none", None),
                CursorShown::Shape(id) => view.cursors.get(&id).cloned(),
            }
        };
        self.area.set_cursor(cursor.as_ref());
    }

    // Drawing.

    fn realized(&self) {
        self.area.make_current();
        let renderer = match self.area.error() {
            Some(error) => Err(error.to_string()),
            None => {
                let is_es = self.area.context().is_some_and(|context| context.uses_es());
                Renderer::new(is_es)
            }
        };
        match renderer {
            Ok(renderer) => {
                if let Some(sink) = self.sink.borrow().as_ref() {
                    sink.set_largest_picture(renderer.largest_picture());
                    sink.set_dmabuf_supported(renderer.supports_dmabuf());
                }
                self.view.borrow_mut().renderer = Some(renderer);
                self.area.queue_render();
            }
            Err(reason) => {
                super::log_error(&format!("the picture cannot be drawn: {reason}"));
                self.view.borrow_mut().refusal.get_or_insert(NO_DRAWING);
                self.refresh_chrome();
            }
        }
    }

    fn unrealized(&self) {
        self.area.make_current();
        if let Some(mut renderer) = self.view.borrow_mut().renderer.take() {
            renderer.delete();
        }
    }

    fn render(&self) {
        let (shown, filter) = {
            let sink = self.sink.borrow();
            (
                sink.as_ref().and_then(FrameSink::take_newest),
                sink.as_ref().map(FrameSink::filter),
            )
        };
        let scale_mode = if self.is_app_stream.get() {
            PictureScale::Fit
        } else {
            picture_scale(self.model.borrow().scale_mode)
        };
        let mut view = self.view.borrow_mut();
        let View {
            renderer,
            picture,
            device_size,
            ..
        } = &mut *view;
        let Some(renderer) = renderer.as_mut() else {
            return;
        };
        if let Some(filter) = filter {
            renderer.set_filter(filter);
        }
        renderer.set_scale_mode(scale_mode);
        // A picture the textures do not take is neither drawn nor reported presented; the
        // sink refuses such pictures once it knows the bound, so only one decoded before it
        // knew comes here.
        let was_dmabuf_supported = renderer.supports_dmabuf();
        let shown = shown.filter(|shown| renderer.upload(&shown.picture));
        if was_dmabuf_supported && !renderer.supports_dmabuf() {
            if let Some(sink) = self.sink.borrow().as_ref() {
                sink.set_dmabuf_supported(false);
            }
        }
        if let Some(shown) = &shown {
            *picture = Some((shown.picture.width(), shown.picture.height()));
        }
        let scale = self.area.scale_factor();
        let (width, height) =
            device_size.unwrap_or((self.area.width() * scale, self.area.height() * scale));
        renderer.draw(width, height);
        let Some(shown) = shown else {
            return;
        };
        let Some(clock) = self.area.frame_clock() else {
            return;
        };
        view.present.drawn(Drawn {
            counter: clock.frame_counter(),
            attempt: shown.attempt,
            frame_id: shown.frame_id,
            drawn_us: now_us(),
        });
        let is_ticking = std::mem::replace(&mut view.is_ticking, true);
        drop(view);
        if !is_ticking {
            let me = self.me.borrow().clone();
            self.area
                .add_tick_callback(move |_, clock| match me.upgrade() {
                    Some(me) => me.ticked(clock),
                    None => glib::ControlFlow::Break,
                });
        }
    }

    /// Reports the pictures whose frames GDK has timed, or waited for long enough.
    fn ticked(&self, clock: &gdk::FrameClock) -> glib::ControlFlow {
        let mut view = self.view.borrow_mut();
        let presented = view.present.settle(clock.frame_counter(), |counter| {
            clock.timings(counter).map(|timings| Timings {
                is_complete: timings.is_complete(),
                presentation_us: timings.presentation_time(),
            })
        });
        let is_done = view.present.is_empty();
        if is_done {
            view.is_ticking = false;
        }
        drop(view);
        if let Some(sink) = self.sink.borrow().as_ref() {
            for report in presented {
                sink.presented(report);
            }
        }
        if is_done {
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    }

    fn resized(&self, (width, height): (i32, i32)) {
        self.view.borrow_mut().device_size = Some((width, height));
        if let Some(session) = self.session() {
            session.viewport(viewport_edge(width), viewport_edge(height));
        }
        self.area.queue_render();
        self.apply_cursor();
    }

    fn mapped(&self, is_mapped: bool) {
        if let Some(sink) = self.sink.borrow().as_ref() {
            sink.set_visible(is_mapped);
        }
        if !is_mapped {
            return;
        }
        let monitor = self.window.surface().and_then(|surface| {
            gdk::Display::default().and_then(|display| display.monitor_at_surface(&surface))
        });
        if let Some(monitor) = monitor {
            self.monitor(&monitor);
        }
        self.area.queue_render();
    }

    fn monitor(&self, monitor: &gdk::Monitor) {
        // GDK gives millihertz, 0 where it does not know.
        let hz = u32::try_from((monitor.refresh_rate() + 500) / 1_000).unwrap_or(0);
        if hz == 0 {
            return;
        }
        if let Some(sink) = self.sink.borrow().as_ref() {
            sink.display_refresh_hz(hz);
        }
    }

    /// The picture in the GL area's own pixels, once one was drawn.
    fn picture_rect(&self, view: &View) -> Option<Rect> {
        let (width, height) = view.picture?;
        let mode = if self.is_app_stream.get() {
            PictureScale::Fit
        } else {
            picture_scale(self.model.borrow().scale_mode)
        };
        place(
            f64::from(self.area.width()),
            f64::from(self.area.height()),
            width,
            height,
            f64::from(self.area.scale_factor()),
            mode,
        )
    }

    // Input.

    fn key(&self, keyval: gdk::Key, keycode: u32, is_down: bool) -> glib::Propagation {
        let Some(code) = evdev_code(keycode) else {
            return glib::Propagation::Proceed;
        };
        if !is_down && code == KEY_M {
            self.mic_chord_up();
        }
        let (area_takes_keys, live_without_card) = {
            let view = self.view.borrow();
            (
                self.area_has_keyboard(&view),
                view.refusal.is_none()
                    && !view.is_finished
                    && !is_over(view.state)
                    && !self.card_view.root.is_visible(),
            )
        };
        let mut swallowed_repeat = false;
        if is_down && !area_takes_keys {
            let mut view = self.view.borrow_mut();
            let handles_locally = live_without_card
                && (view.keys.would_trigger_local_chord(code) || view.keys.is_consumed(code));
            if !handles_locally {
                view.keys.track_modifier(code, true);
                return glib::Propagation::Proceed;
            }
            swallowed_repeat = view.keys.is_consumed(code);
        }
        let has_focus = self.has_view_focus.get();
        let action = {
            let mut view = self.view.borrow_mut();
            if is_down && (!has_focus || !area_takes_keys) {
                if (area_takes_keys && view.keys.would_take_input(code))
                    || view.keys.would_trigger_local_chord(code)
                    || view.keys.is_consumed(code)
                {
                    swallowed_repeat = view.keys.is_consumed(code);
                    view.keys.key(code, true, true)
                } else {
                    // While input is released, leave non-Tab keys to GTK without consuming
                    // latched modifiers or forwarding them to the host.
                    view.keys.track_modifier(code, true);
                    return glib::Propagation::Proceed;
                }
            } else {
                let action = view.keys.key(code, is_down, !has_focus);
                if matches!(
                    action,
                    KeyAction::Forward {
                        is_release_chord: true,
                        ..
                    }
                ) {
                    view.focus.release_chord_typed();
                }
                action
            }
        };
        let Some(session) = self.session() else {
            return glib::Propagation::Proceed;
        };
        match action {
            KeyAction::Forward {
                is_release_chord,
                is_repeat,
            } => {
                if is_release_chord {
                    self.has_view_focus.set(false);
                    self.latch.borrow_mut().cancel_serving();
                }
                let transition = match (is_down, is_repeat) {
                    (false, _) => KeyTransition::Up,
                    (true, true) => KeyTransition::Repeat,
                    (true, false) => KeyTransition::Down,
                };
                // Modifiers latched in the Send Keys menu go down with the first key after
                // they were latched and up with that key, without toggling session focus.
                if is_down && self.has_view_focus.get() {
                    let downs = self.latch.borrow_mut().begin(code, is_repeat);
                    if !downs.is_empty() {
                        self.send(&downs, false);
                        self.sync_latched();
                        self.refresh_chrome();
                    }
                }
                let is_alt_graph = keyval == gdk::Key::ISO_Level3_Shift;
                session.platform_key(code, transition, is_alt_graph);
                if !is_down {
                    let ups = self.latch.borrow_mut().end(code);
                    self.send(&ups, false);
                }
                if is_release_chord {
                    self.settle_shortcuts();
                }
                if area_takes_keys {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
            KeyAction::TakeInput => {
                self.take_input(&session);
                glib::Propagation::Stop
            }
            KeyAction::MicToggleChord => {
                self.mic_chord_down();
                glib::Propagation::Stop
            }
            KeyAction::PillChord => {
                let pinned = !self.is_pill_pinned.get();
                self.is_pill_pinned.set(pinned);
                if pinned {
                    if self.has_view_focus.replace(false) {
                        self.pill_released_input.set(true);
                        {
                            let mut view = self.view.borrow_mut();
                            view.focus.release_chord_typed();
                            view.keys.release_all();
                            view.buttons.take_all();
                        }
                        self.latch.borrow_mut().cancel_serving();
                        session.focus(false);
                    }
                    self.settle_pill();
                    self.settle_shortcuts();
                    self.report_chrome_to_session();
                    if !self.pill.focus_first() {
                        let focus_pill = self.handler(|me, ()| {
                            if me.is_pill_pinned.get() {
                                let _ = me.pill.focus_first();
                            }
                        });
                        glib::idle_add_local_once(move || focus_pill(()));
                    }
                } else {
                    self.pill.close();
                    self.settle_pill();
                    self.area.grab_focus();
                    if self.pill_released_input.replace(false) {
                        self.take_input(&session);
                    }
                    self.settle_shortcuts();
                    self.report_chrome_to_session();
                }
                glib::Propagation::Stop
            }
            KeyAction::FullscreenChord => {
                if !self.is_app_stream.get() {
                    if self.window.is_fullscreen() {
                        self.window.unfullscreen();
                    } else {
                        self.window.fullscreen();
                    }
                }
                glib::Propagation::Stop
            }
            KeyAction::DisplayChord(chord) => {
                let target = self.model.borrow().displays.as_ref().and_then(|list| {
                    let chrome_chord = match chord {
                        KeyDisplayChord::Previous => rdx_app_chrome::keys::DisplayChord::Previous,
                        KeyDisplayChord::Next => rdx_app_chrome::keys::DisplayChord::Next,
                        KeyDisplayChord::Place(place) => {
                            rdx_app_chrome::keys::DisplayChord::Place(place)
                        }
                    };
                    rdx_app_chrome::displays::target(list, chrome_chord)
                });
                if let Some(id) = target {
                    self.select_display(id);
                }
                glib::Propagation::Stop
            }
            KeyAction::Swallow => {
                if area_takes_keys || swallowed_repeat {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
        }
    }

    fn take_input(&self, session: &ViewerSession) {
        self.pill_released_input.set(false);
        self.view.borrow_mut().focus.input_taken();
        self.has_view_focus.set(true);
        session.focus(true);
    }

    fn activity(&self, is_active: bool) {
        let Some(session) = self.session() else {
            self.settle_shortcuts();
            return;
        };
        if is_active {
            if self.view.borrow().focus.window_got_keyboard() {
                self.has_view_focus.set(true);
                session.focus(true);
            }
            self.settle_shortcuts();
            return;
        }
        {
            let mut view = self.view.borrow_mut();
            view.keys.keyboard_lost();
            view.buttons.take_all();
            view.wheel.clear();
        }
        self.has_view_focus.set(false);
        self.mic_focus_lost();
        self.latch.borrow_mut().cancel_serving();
        // The core puts up what the host has held.
        session.focus(false);
        self.settle_shortcuts();
    }

    fn moved(&self, (x, y): (f64, f64)) {
        let point = {
            let mut view = self.view.borrow_mut();
            view.pointer = Some((x, y));
            let is_clamped = view.buttons.is_any_down();
            self.picture_rect(&view)
                .and_then(|rect| wire_point(rect, x, y, is_clamped))
        };
        if let (Some((x, y)), Some(session)) = (point, self.session()) {
            session.pointer(x, y);
        }
        self.apply_cursor();
    }

    fn left(&self) {
        self.view.borrow_mut().pointer = None;
        self.apply_cursor();
    }

    /// Where an event happened in the GL area's own pixels: GDK gives it on the surface.
    fn area_point(&self, event: &gdk::Event) -> Option<(f64, f64)> {
        let (x, y) = event.position()?;
        let native = self.area.native()?;
        let (left, top) = native.surface_transform();
        let point = graphene::Point::new((x - left) as f32, (y - top) as f32);
        let point = native.compute_point(&self.area, &point)?;
        Some((f64::from(point.x()), f64::from(point.y())))
    }

    fn button_event(&self, event: &gdk::Event) -> glib::Propagation {
        let is_down = match event.event_type() {
            gdk::EventType::ButtonPress => true,
            gdk::EventType::ButtonRelease => false,
            _ => return glib::Propagation::Proceed,
        };
        let Some(button) = event
            .downcast_ref::<gdk::ButtonEvent>()
            .and_then(|event| MouseButton::from_gdk(event.button()))
        else {
            return glib::Propagation::Proceed;
        };
        let (Some((x, y)), Some(session)) = (self.area_point(event), self.session()) else {
            return glib::Propagation::Stop;
        };
        if is_down {
            self.pressed(&session, button, (x, y));
        } else {
            self.released(&session, button, (x, y));
        }
        glib::Propagation::Stop
    }

    fn pressed(&self, session: &ViewerSession, button: MouseButton, (x, y): (f64, f64)) {
        self.mark_local_input();
        self.area.grab_focus();
        self.settle_shortcuts();
        if self.view.borrow().input == Some(InputState::Released) || !self.has_view_focus.get() {
            // The click takes input back, and is not sent.
            self.take_input(session);
            return;
        }
        let point = {
            let mut view = self.view.borrow_mut();
            let point = self
                .picture_rect(&view)
                .and_then(|rect| wire_point(rect, x, y, false));
            if point.is_some() {
                view.buttons.press(button);
            }
            point
        };
        if let Some((x, y)) = point {
            session.button(core_button(button), true, x, y);
        }
    }

    fn released(&self, session: &ViewerSession, button: MouseButton, (x, y): (f64, f64)) {
        let point = {
            let mut view = self.view.borrow_mut();
            if !view.buttons.release(button) {
                return;
            }
            self.picture_rect(&view)
                .and_then(|rect| wire_point(rect, x, y, true))
        };
        if let Some((x, y)) = point {
            session.button(core_button(button), false, x, y);
        }
    }

    fn scrolled(&self, (dx, dy, is_notches): (f64, f64, bool)) {
        let step = {
            let mut view = self.view.borrow_mut();
            let Some((x, y)) = view.pointer else {
                return;
            };
            let Some(point) = self
                .picture_rect(&view)
                .and_then(|rect| wire_point(rect, x, y, false))
            else {
                return;
            };
            let (across, down) = wheel_pixels(dx, dy, is_notches);
            view.wheel
                .accumulate(across, down, WheelUnit::Pixel, 0.0)
                .map(|step| (point, step))
        };
        if let (Some(((x, y), (dx, dy))), Some(session)) = (step, self.session()) {
            self.mark_local_input();
            session.wheel(x, y, dx, dy);
        }
    }

    // Closing.

    fn request_close(&self) {
        self.x11_grab.release();
        let (has_session, is_over_now) = {
            let live = self.live.borrow();
            let session = live.session.as_ref();
            (
                session.is_some(),
                session.is_some_and(|session| is_over(session.state())),
            )
        };
        let steps = self
            .view
            .borrow_mut()
            .closing
            .request(now_ms(), has_session, is_over_now);
        for step in steps {
            self.run_step(step);
        }
        self.settle_shortcuts();
        let is_waiting = {
            let view = self.view.borrow();
            view.closing.is_closing() && !view.is_finished
        };
        if is_waiting && !self.close_timer.replace(true) {
            let me = self.me.borrow().clone();
            glib::timeout_add_local(CLOSE_POLL, move || {
                let Some(me) = me.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let step = me.view.borrow_mut().closing.tick(now_ms());
                if let Some(step) = step {
                    me.run_step(step);
                }
                if me.view.borrow().is_finished {
                    glib::ControlFlow::Break
                } else {
                    glib::ControlFlow::Continue
                }
            });
        }
    }

    fn run_step(&self, step: CloseStep) {
        match step {
            CloseStep::EndSession => {
                self.has_view_focus.set(false);
                if let Some(session) = self.session() {
                    session.focus(false);
                    session.close();
                }
            }
            CloseStep::Finish { is_timed_out } => self.finish(is_timed_out),
        }
    }

    /// Takes the presenter down and destroys the window: the reports stop, the decoder is
    /// detached and goes, and only then is the port given back.
    pub fn finish(&self, is_timed_out: bool) {
        let is_replaced = {
            let mut view = self.view.borrow_mut();
            if std::mem::replace(&mut view.is_finished, true) {
                return;
            }
            view.is_replaced
        };
        self.has_view_focus.set(false);
        self.x11_grab.release();
        self.settle_shortcuts();
        self.stop_mic();
        self.stop_sound();
        let Live { session, port } = std::mem::take(&mut *self.live.borrow_mut());
        if let Some(session) = &session {
            session.focus(false);
            session.close();
        }
        let mut sink = self.sink.borrow_mut().take();
        if let Some(sink) = sink.as_mut() {
            sink.close();
        }
        if let Some(port) = port {
            let handle = port as usize as *mut RdxViewerSession;
            // SAFETY: the handle this window took from its session, detached once and not
            // from inside a sink call.
            unsafe { rdx_viewer_session_detach_frame_sink(handle) };
            drop(sink.take());
            let _ = rdx_viewer_session_release_presenter_port(handle);
        }
        drop(sink);
        drop(session);
        inbox::forget(self.number());
        self.window.destroy();
        if let Some(hooks) = self.options.hooks.upgrade() {
            hooks.closed(Closed {
                owner_window: if is_replaced {
                    None
                } else {
                    self.options.owner_window
                },
                is_timed_out,
            });
        }
    }

    fn hooks_changed(&self) {
        if let Some(hooks) = self.options.hooks.upgrade() {
            hooks.changed();
        }
    }
}

/// A side of the viewport as the core takes it.
fn viewport_edge(pixels: i32) -> u16 {
    u16::try_from(pixels.max(0)).unwrap_or(u16::MAX)
}
