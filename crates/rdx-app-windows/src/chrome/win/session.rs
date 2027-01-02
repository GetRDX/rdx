//! The chrome of a session window: the pill with its hint, anchor and popovers, the state
//! card, the statistics and the toast, drawn above the picture and answering to the pointer, the
//! keyboard and screen readers.
//!
//! One kit, always dark, is hosted in the session window itself (`Host`), so that automation
//! and focus are the window's. Its controls are not drawn on the window but each part on a
//! composition visual of its own ([`super::surface`]), which is what lets a part fade and
//! stand rounded over the picture. What the chrome decides is the model's and the pure rules';
//! this joins them to the window.
//!
//! The chrome knows no session. What a control does to one is a [`Command`], which the window
//! carries out; what the session says arrives as the model.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rdx_app_windows::kit::win::{backdrop, Host};
use rdx_app_windows::kit::{
    Action, Content, ControlId, ElementRef, KitEvent, PxPoint, PxRect, Rect, Scale, Signal,
    Variant, SHADOW_REACH,
};
use rdx_viewer_core::facade::{
    pill_anchor_frame, CardAction, HostKeyForgetting, MicUiState, SessionState, Toolbar,
    ToolbarEvents,
};
use windows::core::Result;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::DirectComposition::{IDCompositionDevice, IDCompositionVisual};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    WM_CAPTURECHANGED, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
};

use super::parts::{self, Built, Env, PillBuilt, PillPlace, Scroll, Target, Targets, ToastContent};
use super::surface::{PartVisual, Renderer};
use crate::chrome::keys::{ChordOutcome, PillFocus};
use crate::chrome::layout::PopoverScroll;
use crate::chrome::layout::{self, OUTSIDE};
use crate::chrome::model::{
    CardContent, CardContext, MenuSection, PillItem, PillKind, Popover, QualityField, RowAction,
    RowStyle, SessionModel, VideoHealth,
};
use crate::chrome::motion::{Motion, Presence};
use crate::chrome::toast::ToastRules;
use crate::window::mic::{mic_dot_pulse_alpha, mic_indicator_rect};

/// How often the one clock ticks: the pill's machine, the toast and the card's reason all
/// follow it.
pub const TICK_MS: u32 = 25;
/// While something fades, so that the motion is smooth.
pub const ANIMATING_TICK_MS: u32 = 16;
/// How long the clock runs on after the last input that reached the pill's machine. The
/// longest deadline the core's machine keeps is the four-second peek of a first presentation
/// or a menu command (the 600 ms before it hides start no later than the input that begins
/// them), and a second more covers the ticks' lateness.
const MACHINE_SETTLE_MS: u64 = 5000;
/// How long a state stands before the card adds the reason's sentence to "Reconnecting…".
const REASON_DELAY_MS: u64 = 2000;
/// How long "Copied" replaces "Copy Diagnostics" after a successful diagnostics copy.
const COPIED_FLASH_MS: u64 = 1500;
/// How much of the anchor shows while the pointer is not on it: a faint mark over the
/// picture, clear under the pointer and while it is held.
const ANCHOR_RESTING_OPACITY: f32 = 0.55;
/// One application's window hangs its pill in the middle, under the tab.
const APP_STREAM_PILL_FRACTION: f64 = 0.5;

/// What a control of the chrome asks of the window.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Row(RowAction),
    /// A quality slider moved: the setting it stands for and its value.
    Slide(QualityField, u32),
    /// The volume slider moved to this percent.
    Volume(u32),
    Card(CardAction),
    ToggleFullscreen,
    Disconnect,
    /// The agent's control: Stop while the agent acts, Resume once the owner paused it.
    AgentControl,
    CopyDiagnostics,
    DismissToast,
    ToastAction(usize),
    /// A popover opened or closed, which the pill's machine is told.
    PopoverChanged(bool),
    /// Escape inside the pill: the keyboard goes back to the desktop.
    LeavePill,
    /// The anchor was pressed by a screen reader or the keyboard: the pill peeks.
    PeekPill,
    /// The anchor was pressed, dragged or let go: the anchor and the pill stand anew.
    AnchorMoved,
    /// A drag moved the anchor here, as a fraction of the view's width: to be saved.
    AnchorPlaced(f64),
}

/// Where the pill's machine reports to.
#[derive(Default)]
struct Shown {
    is_shown: AtomicBool,
    is_changed: AtomicBool,
    /// The session has not been told of the last change.
    is_unreported: AtomicBool,
}

impl ToolbarEvents for Shown {
    fn on_toolbar(&self, is_shown: bool) {
        self.is_shown.store(is_shown, Ordering::SeqCst);
        self.is_changed.store(true, Ordering::SeqCst);
        self.is_unreported.store(true, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Stats,
    Card,
    Toast,
    Popover,
    Anchor,
    MicIndicator,
    Pill,
}

const SLOTS: [Slot; 7] = [
    Slot::Stats,
    Slot::Card,
    Slot::Toast,
    Slot::Popover,
    Slot::Anchor,
    Slot::MicIndicator,
    Slot::Pill,
];

/// Where the parts are drawn: the window's composition device, and the visual above the
/// picture that the parts' own go on. The chrome is given them when it draws, so that it
/// needs no composition to decide anything.
#[derive(Clone, Copy)]
pub struct Surfaces<'a> {
    pub device: &'a IDCompositionDevice,
    pub parent: &'a IDCompositionVisual,
}

/// A part: its visual, its motion and the controls it is made of while it stands. The
/// visual is made when the part is first drawn.
struct Part {
    visual: Option<PartVisual>,
    presence: Presence,
    built: Option<Built>,
}

/// What the card's sentence is made from besides the model.
pub struct CardInputs {
    pub name: String,
    pub state_since_ms: u64,
    pub reported: Option<String>,
    pub was_inside_tailscale: bool,
    pub can_retry: bool,
    pub video: VideoHealth,
    /// What clearing the host's saved key came to, until the state changes.
    pub forgetting: Option<HostKeyForgetting>,
}

struct Inner {
    model: SessionModel,
    card_inputs: CardInputs,
    toolbar: Arc<Toolbar>,
    toolbar_events: Arc<Shown>,
    parts: [Part; 7],
    targets: Targets,
    picture: ControlId,
    focus: PillFocus,
    /// The window shows one application's window: no anchor, and the pill only while the
    /// chord pins it.
    is_app_stream: bool,
    pill: Option<PillBuilt>,
    pill_items: Vec<PillItem>,
    pill_hint: Option<String>,
    /// Where the pill that stands was hung.
    pill_place: Option<PillPlace>,
    /// The anchor that stands, in DIPs.
    anchor_rect: Option<Rect>,
    /// The persistent active-microphone indicator dot that stands beside the anchor, in DIPs.
    mic_indicator_rect: Option<Rect>,
    /// The pointer is over the anchor.
    is_anchor_hot: bool,
    /// The anchor is held: this window has the pointer captured for it.
    is_dragging_anchor: bool,
    popover: Option<(Popover, ControlId)>,
    popover_sections: Vec<MenuSection>,
    /// The control of each row of the popover that stands, by the row's id.
    popover_rows: Vec<(String, ControlId)>,
    /// The text of each slider row of the popover that says where it stands, by the row's id.
    popover_labels: Vec<(String, ControlId)>,
    /// How far the open popover is scrolled, and the stops it can land on when it scrolls.
    popover_scroll: f32,
    popover_page: Option<PopoverScroll>,
    /// Wheel motion that has not yet made a whole notch.
    popover_wheel: i16,
    card: Option<CardContent>,
    announced_card: Option<String>,
    stats_values: Vec<ControlId>,
    /// The labels of the rows the panel that stands shows, in order.
    stats_labels: Vec<String>,
    stats_copy_button: Option<ControlId>,
    stats_copied_until_ms: Option<u64>,
    toast_rules: ToastRules,
    toast: Option<ToastContent>,
    built_toast: Option<u64>,
    announced_toast: Option<u64>,
    toast_pointer_over: bool,
    card_refresh_at: Option<u64>,
    /// The clock runs at least until this time: the pill's machine may be waiting for a
    /// deadline of its own, which the core does not say.
    busy_until_ms: u64,
    /// The keyboard is on the state card of a session that is over.
    is_on_card: bool,
    client: (i32, i32),
    /// The composition device, from the first time a part was drawn.
    device: Option<IDCompositionDevice>,
}

pub struct SessionChrome {
    /// The kit hosted in the window: the window's tests read its tree.
    pub(super) host: Rc<Host>,
    /// The window, which takes the pointer while the anchor is dragged.
    hwnd: HWND,
    renderer: Renderer,
    is_reduced: Cell<bool>,
    inner: RefCell<Inner>,
}

/// What a popover is made of besides the states of its rows: its sections, notes and rows
/// with their kinds and texts. Two popovers of one shape differ only by which boxes are on.
fn popover_shape(sections: &[MenuSection]) -> Vec<String> {
    let mut shape = Vec::new();
    for section in sections {
        shape.push(format!(
            "{}|{:?}|{:?}",
            section.id, section.heading, section.note
        ));
        for row in &section.rows {
            let kind = match &row.style {
                RowStyle::Toggle(_) => "toggle".to_owned(),
                RowStyle::Radio(_) => "radio".to_owned(),
                RowStyle::Button => "button".to_owned(),
                RowStyle::Slider(slider) => {
                    format!("slider {}-{} by {}", slider.min, slider.max, slider.step)
                }
                RowStyle::Meter(_) => "meter".to_owned(),
            };
            shape.push(format!("{}|{}|{kind}", row.id, row.title));
        }
    }
    shape
}

fn slot_index(slot: Slot) -> usize {
    SLOTS.iter().position(|s| *s == slot).unwrap_or(0)
}

fn px_rect(scale: Scale, rect: Rect) -> PxRect {
    scale.rect(rect)
}

impl SessionChrome {
    /// The chrome of the window `hwnd`. COM is initialised on this thread. `name` is what the
    /// person called the host.
    pub fn new(
        hwnd: HWND,
        name: &str,
        inputs: CardInputs,
        model: SessionModel,
    ) -> Result<SessionChrome> {
        let host = Rc::new(Host::new(hwnd, Variant::AlwaysDark)?);
        host.set_invalidates_window(false);
        backdrop::set_dark_frame(hwnd, true);
        let renderer = Renderer::new()?;
        let mut parts = Vec::with_capacity(SLOTS.len());
        for slot in SLOTS {
            parts.push(Part {
                visual: None,
                presence: Presence::new(slot == Slot::Pill),
                built: None,
            });
        }
        let parts: [Part; 7] = parts
            .try_into()
            .unwrap_or_else(|_| unreachable!("one part for each slot"));
        let picture = host.update(|kit| {
            kit.add_group(
                kit.root(),
                crate::chrome::words::remote_desktop_of(name),
                Rect::default(),
            )
        });
        let picture = picture.map_err(|error| {
            windows::core::Error::new(
                windows::Win32::Foundation::E_INVALIDARG,
                format!("{error:?}"),
            )
        })?;
        let toolbar_events = Arc::new(Shown {
            is_shown: AtomicBool::new(true),
            is_changed: AtomicBool::new(false),
            is_unreported: AtomicBool::new(false),
        });
        let toolbar = Toolbar::new(toolbar_events.clone());
        let chrome = SessionChrome {
            host,
            hwnd,
            renderer,
            is_reduced: Cell::new(prefers_reduced_motion()),
            inner: RefCell::new(Inner {
                model,
                card_inputs: inputs,
                toolbar,
                toolbar_events,
                parts,
                targets: Targets::new(),
                picture,
                focus: PillFocus::default(),
                is_app_stream: false,
                pill: None,
                pill_items: Vec::new(),
                pill_hint: None,
                pill_place: None,
                anchor_rect: None,
                mic_indicator_rect: None,
                is_anchor_hot: false,
                is_dragging_anchor: false,
                popover: None,
                popover_sections: Vec::new(),
                popover_rows: Vec::new(),
                popover_labels: Vec::new(),
                popover_scroll: 0.0,
                popover_page: None,
                popover_wheel: 0,
                card: None,
                announced_card: None,
                stats_values: Vec::new(),
                stats_labels: Vec::new(),
                stats_copy_button: None,
                stats_copied_until_ms: None,
                toast_rules: ToastRules::default(),
                toast: None,
                built_toast: None,
                announced_toast: None,
                toast_pointer_over: false,
                card_refresh_at: None,
                busy_until_ms: 0,
                is_on_card: false,
                client: (0, 0),
                device: None,
            }),
        };
        Ok(chrome)
    }

    fn scale(&self) -> Scale {
        self.host.view(|kit| kit.scale())
    }

    fn env<R>(&self, f: impl FnOnce(&Env<'_>) -> R) -> R {
        let (metrics, scale) = self.host.view(|kit| (kit.theme().metrics, kit.scale()));
        let (width, height) = self.inner.borrow().client;
        let view = (scale.dip(width), scale.dip(height));
        f(&Env {
            painter: &self.renderer.painter,
            metrics,
            view,
        })
    }

    // The model.

    /// Changes what the chrome shows of the session. Call [`Self::refresh`] after.
    pub fn with_model<R>(&self, f: impl FnOnce(&mut SessionModel) -> R) -> R {
        f(&mut self.inner.borrow_mut().model)
    }

    pub fn model_snapshot<R>(&self, f: impl FnOnce(&SessionModel) -> R) -> R {
        f(&self.inner.borrow().model)
    }

    pub fn set_card_inputs(&self, f: impl FnOnce(&mut CardInputs)) {
        f(&mut self.inner.borrow_mut().card_inputs);
    }

    /// The session reported a state at `now_ms`.
    pub fn state_changed(&self, state: SessionState, now_ms: u64) {
        let toolbar = {
            let mut inner = self.inner.borrow_mut();
            inner.model.state = state;
            inner.card_inputs.state_since_ms = now_ms;
            inner.card_inputs.forgetting = None;
            inner.card_refresh_at = matches!(state, SessionState::Recovering { .. })
                .then_some(now_ms + REASON_DELAY_MS);
            if matches!(
                state,
                SessionState::Failed { .. } | SessionState::Ended { .. }
            ) {
                // Nothing is sent any more.
                inner.model.clipboard.session_ended();
                inner.model.input = None;
            }
            inner.toolbar.clone()
        };
        self.touch(now_ms);
        toolbar.presenting(matches!(state, SessionState::Presenting), now_ms);
        self.after_toolbar(now_ms);
    }

    // The pill's machine.

    /// Applies what the pill's machine said since the last look.
    fn after_toolbar(&self, now_ms: u64) {
        let events = self.inner.borrow().toolbar_events.clone();
        if !events.is_changed.swap(false, Ordering::SeqCst) {
            return;
        }
        self.show_pill(now_ms);
    }

    /// The pill shows as the machine says, and in one application's window only while the
    /// chord pins it.
    fn show_pill(&self, now_ms: u64) {
        let is_shown = self.is_pill_shown();
        let motion = self.motion();
        let mut inner = self.inner.borrow_mut();
        inner.parts[slot_index(Slot::Pill)]
            .presence
            .set_shown(is_shown, now_ms, motion);
    }

    fn is_pill_shown(&self) -> bool {
        let inner = self.inner.borrow();
        let is_allowed = !inner.is_app_stream || inner.focus.is_pinned();
        is_allowed && inner.toolbar_events.is_shown.load(Ordering::SeqCst)
    }

    fn motion(&self) -> Motion {
        if self.is_reduced.get() {
            Motion::Reduced
        } else {
            Motion::Standard
        }
    }

    /// Where the pointer is over the view, in client pixels, or None when it left.
    pub fn pointer_moved(&self, at: Option<(i32, i32)>, is_button_held: bool, now_ms: u64) {
        let scale = self.scale();
        let (point, width, toolbar) = {
            let inner = self.inner.borrow();
            (
                layout::machine_point(at, scale.factor()),
                f64::from(scale.dip(inner.client.0)),
                inner.toolbar.clone(),
            )
        };
        let (x, y) = if at.is_some() { point } else { OUTSIDE };
        let is_hot = at.is_some_and(|at| self.is_on_anchor(at));
        self.inner.borrow_mut().is_anchor_hot = is_hot;
        self.touch(now_ms);
        toolbar.pointer(x, y, width, is_button_held, now_ms);
        self.after_toolbar(now_ms);
    }

    pub fn desktop_clicked(&self, now_ms: u64) {
        let toolbar = self.inner.borrow().toolbar.clone();
        self.touch(now_ms);
        toolbar.desktop_click(now_ms);
        self.after_toolbar(now_ms);
    }

    pub fn menu_command_ran(&self, now_ms: u64) {
        let toolbar = self.inner.borrow().toolbar.clone();
        self.touch(now_ms);
        toolbar.menu_command(now_ms);
        self.after_toolbar(now_ms);
    }

    /// The chord: pins or unpins the pill, and moves the keyboard in or out.
    pub fn chord(&self, now_ms: u64) -> ChordOutcome {
        let (outcome, toolbar) = {
            let mut inner = self.inner.borrow_mut();
            (inner.focus.chord(), inner.toolbar.clone())
        };
        if outcome.toggles_pin {
            self.touch(now_ms);
            toolbar.toggle(now_ms);
        }
        self.after_toolbar(now_ms);
        if outcome.toggles_pin && self.inner.borrow().is_app_stream {
            // The pin alone decides here, whatever the machine said: the pill comes and goes
            // with it, and the session hears of it.
            self.show_pill(now_ms);
            let events = self.inner.borrow().toolbar_events.clone();
            events.is_unreported.store(true, Ordering::SeqCst);
        }
        if outcome.enters_pill {
            self.enter_keyboard();
        } else {
            self.host.update(|kit| kit.clear_focus());
        }
        outcome
    }

    /// Escape inside the pill, or a click away: the keyboard goes back, the pin stays.
    pub fn escape(&self) {
        self.inner.borrow_mut().focus.escape();
        self.host.update(|kit| kit.clear_focus());
    }

    /// Takes the pin and the keyboard from the pill: whether it was pinned. One application's
    /// window does this on Escape and on a click back into the application, so that its pill
    /// is never left pinned behind the person; the pill goes with the pin, and the session
    /// hears of it.
    pub fn unpin(&self, now_ms: u64) -> bool {
        let (was_pinned, toolbar, events) = {
            let mut inner = self.inner.borrow_mut();
            (
                inner.focus.unpin(),
                inner.toolbar.clone(),
                inner.toolbar_events.clone(),
            )
        };
        if !was_pinned {
            return false;
        }
        self.host.update(|kit| kit.clear_focus());
        self.touch(now_ms);
        toolbar.toggle(now_ms);
        self.after_toolbar(now_ms);
        self.show_pill(now_ms);
        events.is_unreported.store(true, Ordering::SeqCst);
        true
    }

    pub fn has_keyboard(&self) -> bool {
        let inner = self.inner.borrow();
        inner.focus.is_inside() || inner.is_on_card
    }

    /// The keyboard enters at the pill's first button: the anchor, which stands before the
    /// pill in the keyboard's order, is not where the chord leads.
    fn enter_keyboard(&self) {
        let _events = self.host.update(|kit| kit.enter(true));
        let first = self
            .inner
            .borrow()
            .pill
            .as_ref()
            .and_then(|pill| pill.buttons.first().map(|(_, id, _)| *id));
        if let Some(id) = first {
            self.host.update(|kit| {
                let _ = kit.perform(Action::SetFocus(ElementRef::control(id)));
            });
        }
    }

    /// The state card of a session that is over takes the keyboard, so that Return closes
    /// it: nothing is being sent to the host any more.
    fn card_takes_keyboard(&self) {
        let first = {
            let inner = self.inner.borrow();
            inner.card.as_ref().and_then(|_| {
                inner.parts[slot_index(Slot::Card)]
                    .built
                    .as_ref()
                    .map(|built| built.group)
            })
        };
        let Some(group) = first else {
            return;
        };
        let button = self.first_button_under(group);
        if let Some(button) = button {
            self.host.update(|kit| {
                let _ = kit.perform(Action::SetFocus(ElementRef::control(button)));
            });
            self.inner.borrow_mut().is_on_card = true;
        }
    }

    fn first_button_under(&self, group: ControlId) -> Option<ControlId> {
        let snapshot = self.host.view(|kit| kit.snapshot());
        snapshot
            .elements()
            .iter()
            .find(|element| {
                element.parent == Some(ElementRef::control(group))
                    && element.focusable
                    && element.key.item.is_none()
            })
            .map(|element| element.key.control)
    }

    // Layout.

    /// The client area changed size or scale.
    pub fn resized(&self, client: (i32, i32), picture: Option<Rect>, now_ms: u64) -> Result<()> {
        self.inner.borrow_mut().client = client;
        let scale = self.scale();
        let view = Rect::new(0.0, 0.0, scale.dip(client.0), scale.dip(client.1));
        let id = self.inner.borrow().picture;
        self.host.update(|kit| {
            kit.set_viewport(view);
            let _ = kit.set_bounds(id, picture.unwrap_or_default());
        });
        // Everything stands where the view says: built again.
        self.rebuild_all(now_ms)
    }

    /// The picture's rectangle in DIPs, for the one element a screen reader finds for it.
    pub fn picture_placed(&self, picture: Rect) {
        let id = self.inner.borrow().picture;
        self.host.update(|kit| {
            let _ = kit.set_bounds(id, picture);
        });
    }

    pub fn set_scale(&self, dpi: u32) {
        let scale = Scale::from_dpi(dpi);
        self.host.update(|kit| {
            kit.set_scale(scale);
        });
    }

    pub fn scale_changed(&self, dpi: u32, client: (i32, i32), now_ms: u64) -> Result<()> {
        let scale = Scale::from_dpi(dpi);
        self.inner.borrow_mut().client = client;
        self.host.update(|kit| {
            kit.set_scale(scale);
            kit.set_viewport(Rect::new(
                0.0,
                0.0,
                scale.dip(client.0),
                scale.dip(client.1),
            ));
        });
        self.rebuild_all(now_ms)
    }

    fn rebuild_all(&self, now_ms: u64) -> Result<()> {
        self.tear_down_all();
        self.refresh(now_ms)
    }

    fn tear_down_all(&self) {
        for slot in SLOTS {
            self.remove(slot);
        }
        let mut inner = self.inner.borrow_mut();
        inner.pill = None;
        inner.pill_items.clear();
        inner.pill_hint = None;
        inner.pill_place = None;
        inner.anchor_rect = None;
        inner.mic_indicator_rect = None;
        inner.popover_sections.clear();
        inner.card = None;
        inner.built_toast = None;
        inner.targets.clear();
    }

    fn remove(&self, slot: Slot) {
        let group = {
            let mut inner = self.inner.borrow_mut();
            inner.parts[slot_index(slot)].built.take()
        };
        if let Some(built) = group {
            self.host.update(|kit| {
                let _ = kit.remove(built.group);
            });
            let mut inner = self.inner.borrow_mut();
            let host = &self.host;
            inner.targets.retain(|id, _| {
                host.view(|kit| kit.snapshot())
                    .get(ElementRef::control(*id))
                    .is_some()
            });
        }
    }

    // Keeping the parts as the model says.

    /// Makes the parts what the model says now. `now_ms` is the shell's clock.
    pub fn refresh(&self, now_ms: u64) -> Result<()> {
        self.refresh_anchor(now_ms)?;
        self.refresh_mic_indicator(now_ms)?;
        self.refresh_pill(now_ms)?;
        self.refresh_popover(now_ms)?;
        self.refresh_card(now_ms)?;
        self.refresh_stats(now_ms)?;
        self.refresh_toast(now_ms)
    }

    fn pill_rect(&self) -> Rect {
        self.inner
            .borrow()
            .pill
            .as_ref()
            .map_or_else(Rect::default, |pill| pill.panel.whole)
    }

    /// Where the pill hangs across the view, as a fraction of its width: from the anchor, and
    /// in one application's window centred under the tab on its top edge.
    fn pill_fraction(&self) -> f64 {
        let inner = self.inner.borrow();
        if inner.is_app_stream {
            APP_STREAM_PILL_FRACTION
        } else {
            inner.toolbar.anchor()
        }
    }

    /// The anchor's rectangle in DIPs, for the view as it is now, whether or not it shows.
    fn anchor_frame(&self) -> Rect {
        let fraction = self.pill_fraction();
        let width = self.env(|env| env.view.0);
        let frame = pill_anchor_frame(f64::from(width), 0.0, fraction);
        Rect::new(
            frame.left as f32,
            frame.top as f32,
            frame.width as f32,
            frame.height as f32,
        )
    }

    /// Whether `at` (client pixels) is on the anchor that shows.
    fn is_on_anchor(&self, at: (i32, i32)) -> bool {
        let scale = self.scale();
        let inner = self.inner.borrow();
        let part = &inner.parts[slot_index(Slot::Anchor)];
        part.presence.is_shown()
            && part.built.as_ref().is_some_and(|built| {
                px_rect(scale, built.rect).contains(PxPoint { x: at.0, y: at.1 })
            })
    }

    /// The anchor shows while the session presents, where the machine places it. Built
    /// again, it takes the pill with it: the pill hangs from it and stands after it in the
    /// keyboard's order.
    fn refresh_anchor(&self, now_ms: u64) -> Result<()> {
        let is_shown = {
            let inner = self.inner.borrow();
            !inner.is_app_stream && inner.toolbar.is_anchor_shown()
        };
        if !is_shown {
            // A held anchor that goes away lets go of the pointer. The session stopped
            // presenting meanwhile; where the drag had got to is not saved.
            if self.inner.borrow().is_dragging_anchor {
                let _not_saved = self.end_anchor_drag(now_ms, true);
            }
            self.inner.borrow_mut().anchor_rect = None;
            self.hide(Slot::Anchor, now_ms, Motion::Standard);
            return Ok(());
        }
        let rect = self.anchor_frame();
        let is_current = {
            let inner = self.inner.borrow();
            inner.parts[slot_index(Slot::Anchor)].built.is_some() && inner.anchor_rect == Some(rect)
        };
        if is_current {
            return Ok(());
        }
        self.remove(Slot::Anchor);
        let built = {
            let mut targets = std::mem::take(&mut self.inner.borrow_mut().targets);
            let built = parts::build_anchor(&self.host, rect, &mut targets);
            self.inner.borrow_mut().targets = targets;
            built
        }?;
        let motion = self.motion();
        let mut inner = self.inner.borrow_mut();
        let part = &mut inner.parts[slot_index(Slot::Anchor)];
        part.built = Some(built);
        part.presence.set_shown(true, now_ms, motion);
        inner.anchor_rect = Some(rect);
        inner.pill_place = None;
        Ok(())
    }

    /// Persistent pulsing live-microphone indicator dot beside the top-edge anchor: stays
    /// visible even while the session pill auto-hides whenever `model.mic_active_indicator` is
    /// true.
    fn refresh_mic_indicator(&self, now_ms: u64) -> Result<()> {
        let (is_active, toolbar) = {
            let inner = self.inner.borrow();
            (inner.model.mic_active_indicator, inner.toolbar.clone())
        };
        toolbar.set_mic_active(is_active);
        if !is_active {
            self.inner.borrow_mut().mic_indicator_rect = None;
            self.hide(Slot::MicIndicator, now_ms, Motion::Standard);
            return Ok(());
        }
        let view_width = self.env(|env| env.view.0);
        let rect = mic_indicator_rect(self.anchor_frame(), view_width);
        let is_current = {
            let inner = self.inner.borrow();
            inner.parts[slot_index(Slot::MicIndicator)].built.is_some()
                && inner.mic_indicator_rect == Some(rect)
        };
        if is_current {
            return Ok(());
        }
        self.remove(Slot::MicIndicator);
        let built = parts::build_mic_indicator(&self.host, rect)?;
        let motion = self.motion();
        let mut inner = self.inner.borrow_mut();
        let part = &mut inner.parts[slot_index(Slot::MicIndicator)];
        part.built = Some(built);
        part.presence.set_shown(true, now_ms, motion);
        inner.mic_indicator_rect = Some(rect);
        Ok(())
    }

    fn refresh_pill(&self, now_ms: u64) -> Result<()> {
        let (items, hint) = {
            let inner = self.inner.borrow();
            (inner.model.pill_items(), inner.model.hint())
        };
        let place = PillPlace {
            fraction: self.pill_fraction(),
            anchor_bottom: self.anchor_frame().bottom(),
        };
        let (is_current, focused) = {
            let inner = self.inner.borrow();
            (
                inner.pill.is_some()
                    && inner.pill_items == items
                    && inner.pill_hint == hint
                    && inner.pill_place == Some(place),
                self.focused_pill_kind(&inner),
            )
        };
        if is_current {
            return Ok(());
        }
        self.remove(Slot::Pill);
        let built = self.env(|env| {
            let mut targets = std::mem::take(&mut self.inner.borrow_mut().targets);
            let built = parts::build_pill(
                env,
                &self.host,
                &items,
                hint.as_deref(),
                place,
                &mut targets,
            );
            self.inner.borrow_mut().targets = targets;
            built
        })?;
        let toolbar = {
            let mut inner = self.inner.borrow_mut();
            let part = &mut inner.parts[slot_index(Slot::Pill)];
            part.built = Some(built.part.clone());
            inner.pill = Some(built.clone());
            inner.pill_items = items;
            inner.pill_hint = hint;
            inner.pill_place = Some(place);
            inner.toolbar.clone()
        };
        // The machine needs the rectangle valid before it can show the pill, and while it
        // is hidden.
        let capsule = built.panel.capsule;
        toolbar.pill_bounds(
            f64::from(capsule.x),
            f64::from(capsule.y),
            f64::from(capsule.w),
            f64::from(capsule.h),
        );
        self.after_toolbar(now_ms);
        // The pill was rebuilt while the keyboard was in it: it keeps its place.
        if let Some(kind) = focused {
            let id = built
                .buttons
                .iter()
                .find(|(k, ..)| *k == kind)
                .map(|(_, id, _)| *id);
            if let Some(id) = id {
                self.host.update(|kit| {
                    let _ = kit.perform(Action::SetFocus(ElementRef::control(id)));
                });
            }
        }
        // A popover hangs from its button, which is a new control now.
        let open = self.inner.borrow().popover.map(|(popover, _)| popover);
        if let Some(popover) = open {
            self.reanchor_popover(popover);
        }
        Ok(())
    }

    fn focused_pill_kind(&self, inner: &Inner) -> Option<PillKind> {
        let focus = self.host.view(|kit| kit.focus())?;
        match inner.targets.get(&focus) {
            Some(Target::Pill(kind)) if inner.focus.is_inside() => Some(*kind),
            _ => None,
        }
    }

    fn reanchor_popover(&self, popover: Popover) {
        let anchor = self.inner.borrow().pill.as_ref().and_then(|pill| {
            pill.buttons
                .iter()
                .find(|(kind, ..)| kind.popover() == Some(popover))
                .map(|(_, id, _)| *id)
        });
        match anchor {
            Some(id) => self.inner.borrow_mut().popover = Some((popover, id)),
            None => self.inner.borrow_mut().popover = None,
        }
        self.remove(Slot::Popover);
        self.inner.borrow_mut().popover_sections.clear();
    }

    fn refresh_popover(&self, now_ms: u64) -> Result<()> {
        let open = self.inner.borrow().popover;
        let Some((popover, anchor)) = open else {
            self.hide(Slot::Popover, now_ms, Motion::Popover);
            return Ok(());
        };
        let sections = self.inner.borrow().model.sections(popover);
        let is_built = self.inner.borrow().parts[slot_index(Slot::Popover)]
            .built
            .is_some();
        if is_built {
            let same_shape = {
                let inner = self.inner.borrow();
                if inner.popover_sections == sections {
                    return Ok(());
                }
                popover_shape(&inner.popover_sections) == popover_shape(&sections)
            };
            if same_shape {
                // Only the states of its rows changed: the rows say so in place, which keeps
                // the keyboard where it is.
                self.sync_popover(&sections);
                let mut inner = self.inner.borrow_mut();
                inner.popover_sections = sections;
                return Ok(());
            }
        }
        let focused = self.focused_row_id();
        let anchor_rect = self
            .inner
            .borrow()
            .pill
            .as_ref()
            .and_then(|pill| {
                pill.buttons
                    .iter()
                    .find(|(_, id, _)| *id == anchor)
                    .map(|b| b.2)
            })
            .unwrap_or_default();
        let pill = self.pill_rect();
        self.remove(Slot::Popover);
        let scroll = self.inner.borrow().popover_scroll;
        let parts::PopoverBuilt {
            part: built,
            rows,
            labels,
            page,
        } = self.env(|env| {
            let mut targets = std::mem::take(&mut self.inner.borrow_mut().targets);
            let built = parts::build_popover(
                env,
                &self.host,
                &sections,
                anchor_rect,
                pill,
                scroll,
                &mut targets,
            );
            self.inner.borrow_mut().targets = targets;
            built
        })?;
        let motion = if self.is_reduced.get() {
            Motion::Reduced
        } else {
            Motion::Popover
        };
        let restored = focused
            .as_ref()
            .and_then(|id| rows.iter().find(|(row, _)| row == id))
            .map(|(_, control)| *control);
        {
            let mut inner = self.inner.borrow_mut();
            let part = &mut inner.parts[slot_index(Slot::Popover)];
            part.built = Some(built);
            part.presence.set_shown(true, now_ms, motion);
            inner.popover_sections = sections;
            inner.popover_rows = rows;
            inner.popover_labels = labels;
            inner.popover_scroll = page.scroll;
            inner.popover_page = page.is_paged().then_some(page);
        }
        // A popover built again while the keyboard was in a row of it keeps its place.
        if let Some(control) = restored {
            self.host.update(|kit| {
                let _ = kit.perform(Action::SetFocus(ElementRef::control(control)));
            });
        }
        Ok(())
    }

    /// The id of the popover's row the keyboard is on, if it is on one.
    fn focused_row_id(&self) -> Option<String> {
        let focus = self.host.view(|kit| kit.focus())?;
        match self.inner.borrow().targets.get(&focus) {
            Some(Target::Row(id, ..)) => Some(id.clone()),
            Some(Target::Scroll(direction)) => Some(parts::scroll_id(*direction).to_owned()),
            _ => None,
        }
    }

    /// Makes the rows that stand say what `sections` say, for rows of the same kind. A slider
    /// the pointer holds keeps the value under the pointer: it is where the person put it,
    /// and what the model says may be a report that was on its way before.
    fn sync_popover(&self, sections: &[MenuSection]) {
        let is_dragging = self.host.is_capturing();
        let rows: Vec<(ControlId, Option<ControlId>, &crate::chrome::model::MenuRow)> = {
            let inner = self.inner.borrow();
            sections
                .iter()
                .flat_map(|section| &section.rows)
                .filter_map(|row| {
                    let control = inner
                        .popover_rows
                        .iter()
                        .find(|(id, _)| *id == row.id)
                        .map(|(_, control)| *control)?;
                    let label = inner
                        .popover_labels
                        .iter()
                        .find(|(id, _)| *id == row.id)
                        .map(|(_, label)| *label);
                    Some((control, label, row))
                })
                .collect()
        };
        self.host.update(|kit| {
            for (control, label, row) in &rows {
                match &row.style {
                    RowStyle::Toggle(is_on) | RowStyle::Radio(is_on) => {
                        let _ = kit.set_toggled(*control, *is_on);
                    }
                    RowStyle::Slider(slider) => {
                        if !is_dragging {
                            let _ = kit.set_slider_value(*control, f64::from(slider.value));
                        }
                        if let Some(label) = label {
                            let _ = kit.set_text(*label, slider.text.clone());
                        }
                    }
                    RowStyle::Meter(percent) => {
                        let _ = kit.set_meter_value(*control, *percent);
                        if let Some(label) = label {
                            let _ = kit.set_text(*label, row.title.clone());
                        }
                    }
                    RowStyle::Button => {}
                }
                // The spoken name carries the state, which a row's words change with.
                let _ = kit.set_name(*control, row.spoken.clone());
                let _ = kit.set_enabled(*control, row.is_enabled);
            }
        });
        let mut inner = self.inner.borrow_mut();
        for (control, _, row) in rows {
            inner.targets.insert(
                control,
                Target::Row(row.id.clone(), row.action.clone(), row.closes_popover),
            );
        }
    }

    /// Hides a part: its controls go at once, so nothing under it answers, and its picture
    /// fades out.
    fn hide(&self, slot: Slot, now_ms: u64, motion: Motion) {
        let had = self.inner.borrow().parts[slot_index(slot)].built.is_some();
        if had {
            self.remove(slot);
        }
        let motion = if self.is_reduced.get() {
            Motion::Reduced
        } else {
            motion
        };
        self.inner.borrow_mut().parts[slot_index(slot)]
            .presence
            .set_shown(false, now_ms, motion);
    }

    fn refresh_card(&self, now_ms: u64) -> Result<()> {
        let card = {
            let inner = self.inner.borrow();
            let inputs = &inner.card_inputs;
            inner.model.card(&CardContext {
                name: &inputs.name,
                elapsed_ms: now_ms.saturating_sub(inputs.state_since_ms),
                was_inside_tailscale: inputs.was_inside_tailscale,
                reported: inputs.reported.clone(),
                can_retry: inputs.can_retry,
                video: inputs.video,
                forgetting: inputs.forgetting.clone(),
            })
        };
        let is_built = self.inner.borrow().parts[slot_index(Slot::Card)]
            .built
            .is_some();
        if card == self.inner.borrow().card && (is_built || card.is_none()) {
            return Ok(());
        }
        self.remove(Slot::Card);
        self.inner.borrow_mut().is_on_card = false;
        match &card {
            None => self.hide(Slot::Card, now_ms, Motion::Standard),
            Some(content) => {
                let built = self.env(|env| {
                    let mut targets = std::mem::take(&mut self.inner.borrow_mut().targets);
                    let built = parts::build_card(env, &self.host, content, &mut targets);
                    self.inner.borrow_mut().targets = targets;
                    built
                })?;
                let motion = self.motion();
                let mut inner = self.inner.borrow_mut();
                let part = &mut inner.parts[slot_index(Slot::Card)];
                part.built = Some(built);
                part.presence.set_shown(true, now_ms, motion);
            }
        }
        // Cards are announced as they appear, and again when the sentence under one changes.
        let spoken = card.as_ref().map(|c| {
            [c.title.as_deref(), c.sentence.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
        });
        let is_new = spoken != self.inner.borrow().announced_card;
        self.inner.borrow_mut().card = card.clone();
        if is_new {
            self.inner.borrow_mut().announced_card = spoken.clone();
            if let Some(text) = spoken {
                self.host.announce(&text);
            }
        }
        // A session that is over sends nothing: the keyboard is the card's.
        let is_over = matches!(
            self.inner.borrow().model.state,
            SessionState::Failed { .. } | SessionState::Ended { .. }
        );
        if is_over && card.as_ref().is_some_and(|c| !c.buttons.is_empty()) {
            self.card_takes_keyboard();
        }
        Ok(())
    }

    fn refresh_stats(&self, now_ms: u64) -> Result<()> {
        let rows = {
            let inner = self.inner.borrow();
            inner
                .model
                .is_showing_statistics
                .then(|| inner.model.stat_rows())
                .filter(|rows| !rows.is_empty())
        };
        let Some(mut rows) = rows else {
            self.hide(Slot::Stats, now_ms, Motion::Standard);
            let mut inner = self.inner.borrow_mut();
            inner.stats_values.clear();
            inner.stats_labels.clear();
            inner.stats_copy_button = None;
            inner.stats_copied_until_ms = None;
            return Ok(());
        };
        let pill = self.pill_rect();
        // The panel keeps to the view: the rows that come last, the host's, give way first.
        let capacity = self.env(|env| parts::stats_capacity(env, pill));
        rows.truncate(capacity);
        let labels: Vec<String> = rows.iter().map(|row| row.label.clone()).collect();
        let (is_built, is_current, is_copied) = {
            let inner = self.inner.borrow();
            let is_built = inner.parts[slot_index(Slot::Stats)].built.is_some();
            (
                is_built,
                is_built && inner.stats_labels == labels,
                inner
                    .stats_copied_until_ms
                    .is_some_and(|until| now_ms < until),
            )
        };
        if is_current {
            // The numbers change each second: the texts say so in place.
            let values = self.inner.borrow().stats_values.clone();
            self.host.update(|kit| {
                for (id, row) in values.iter().zip(&rows) {
                    let _ = kit.set_text(*id, row.value.clone());
                }
            });
            return Ok(());
        }
        // A number that arrived or went changes which rows there are: built again.
        if is_built {
            self.remove(Slot::Stats);
        }
        let (part, values, copy_button) = self.env(|env| {
            let mut targets = std::mem::take(&mut self.inner.borrow_mut().targets);
            let built = parts::build_stats(env, &self.host, &rows, pill, is_copied, &mut targets);
            self.inner.borrow_mut().targets = targets;
            built
        })?;
        let motion = self.motion();
        let mut inner = self.inner.borrow_mut();
        let slot = &mut inner.parts[slot_index(Slot::Stats)];
        slot.built = Some(part);
        slot.presence.set_shown(true, now_ms, motion);
        inner.stats_values = values;
        inner.stats_labels = labels;
        inner.stats_copy_button = Some(copy_button);
        Ok(())
    }

    /// Briefly swaps the stats panel's Copy Diagnostics label to "Copied" so the click has
    /// visible confirmation.
    pub fn mark_diagnostics_copied(&self, now_ms: u64) {
        let button = {
            let mut inner = self.inner.borrow_mut();
            inner.stats_copied_until_ms = Some(now_ms.saturating_add(COPIED_FLASH_MS));
            inner.stats_copy_button
        };
        if let Some(id) = button {
            self.set_copy_button_label(id, crate::chrome::words::DIAGNOSTICS_COPIED);
        }
    }

    fn set_copy_button_label(&self, id: ControlId, label: &str) {
        self.host.update(|kit| {
            let _ = kit.set_name(id, label);
            let _ = kit.set_content(id, Content::Row(label.to_owned()));
        });
    }

    /// A toast to show: one at a time, a newer one replaces it. It waits while a mouse
    /// button is held and appears at the release.
    pub fn show_toast(&self, message: String, actions: Vec<String>) -> u64 {
        let mut inner = self.inner.borrow_mut();
        let id = inner.toast.as_ref().map_or(1, |toast| toast.id + 1);
        inner.toast = Some(ToastContent {
            id,
            message,
            actions,
        });
        inner.toast_rules.show(id);
        id
    }

    /// Whether a toast shows or waits to: false once it expired or was withdrawn.
    pub fn is_toast_active(&self) -> bool {
        self.inner.borrow().toast_rules.is_active()
    }

    /// The core no longer holds the condition.
    pub fn withdraw_toast(&self) {
        self.inner.borrow_mut().toast_rules.withdraw();
    }

    fn refresh_toast(&self, now_ms: u64) -> Result<()> {
        let (visible, built) = {
            let inner = self.inner.borrow();
            (inner.toast_rules.visible(), inner.built_toast)
        };
        if visible == built {
            return Ok(());
        }
        self.remove(Slot::Toast);
        self.inner.borrow_mut().built_toast = visible;
        let Some(id) = visible else {
            self.inner.borrow_mut().toast_pointer_over = false;
            self.hide(Slot::Toast, now_ms, Motion::Standard);
            return Ok(());
        };
        let content = self.inner.borrow().toast.clone().filter(|t| t.id == id);
        let Some(content) = content else {
            return Ok(());
        };
        let pill = self.pill_rect();
        let built = self.env(|env| {
            let mut targets = std::mem::take(&mut self.inner.borrow_mut().targets);
            let built = parts::build_toast(env, &self.host, &content, pill, &mut targets);
            self.inner.borrow_mut().targets = targets;
            built
        })?;
        let motion = self.motion();
        {
            let mut inner = self.inner.borrow_mut();
            let slot = &mut inner.parts[slot_index(Slot::Toast)];
            slot.built = Some(built);
            slot.presence.set_shown(true, now_ms, motion);
        }
        // Announced once, as a status message, without moving focus: not again when the
        // window's size has the toast built again.
        if self.inner.borrow_mut().announced_toast.replace(content.id) != Some(content.id) {
            self.host.announce(&content.message);
        }
        Ok(())
    }

    // Time.

    /// The one clock. Returns how long to wait for the next tick, or None when nothing
    /// animates and nothing is due: the window stops its timer and starts it again when
    /// [`Self::wants_tick`] says so.
    pub fn tick(&self, now_ms: u64, is_button_held: bool) -> Result<Option<u32>> {
        let toolbar = self.inner.borrow().toolbar.clone();
        toolbar.tick(now_ms);
        self.after_toolbar(now_ms);
        {
            let mut inner = self.inner.borrow_mut();
            let over = inner.toast_pointer_over;
            inner.toast_rules.update(now_ms, over, is_button_held);
        }
        let reason_is_due = self
            .inner
            .borrow()
            .card_refresh_at
            .is_some_and(|due| now_ms >= due);
        if reason_is_due {
            self.inner.borrow_mut().card_refresh_at = None;
        }
        self.refresh_toast(now_ms)?;
        if reason_is_due {
            self.refresh_card(now_ms)?;
        }
        let copied_expired = {
            let mut inner = self.inner.borrow_mut();
            if inner
                .stats_copied_until_ms
                .is_some_and(|until| now_ms >= until)
            {
                inner.stats_copied_until_ms = None;
                inner.stats_copy_button
            } else {
                None
            }
        };
        if let Some(id) = copied_expired {
            self.set_copy_button_label(id, crate::chrome::words::COPY_DIAGNOSTICS);
        }
        let is_animating = {
            let inner = self.inner.borrow();
            (inner.model.mic_active_indicator && !self.is_reduced.get())
                || inner
                    .parts
                    .iter()
                    .any(|part| part.presence.is_animating(now_ms))
        };
        self.frame(now_ms, false)?;
        Ok(self.wants_tick(now_ms).then_some(if is_animating {
            ANIMATING_TICK_MS
        } else {
            TICK_MS
        }))
    }

    /// Whether the clock has anything to do at `now_ms`: a part that fades, a toast that
    /// shows or waits, the card's reason that is due, the pulsing live-microphone dot, a live
    /// microphone meter in an open Microphone popover, or the pill's machine.
    pub fn wants_tick(&self, now_ms: u64) -> bool {
        let inner = self.inner.borrow();
        let is_mic_pulsing = inner.model.mic_active_indicator && !self.is_reduced.get();
        let is_mic_meter_live = inner.popover.map(|(p, _)| p) == Some(Popover::Microphone)
            && matches!(inner.model.mic, MicUiState::Starting | MicUiState::Active);
        now_ms < inner.busy_until_ms
            || inner.toast_rules.is_active()
            || inner.card_refresh_at.is_some()
            || inner.stats_copied_until_ms.is_some()
            || is_mic_pulsing
            || is_mic_meter_live
            || inner
                .parts
                .iter()
                .any(|part| part.presence.is_animating(now_ms))
    }

    /// An input reached the pill's machine or the session changed: the clock runs on for
    /// the longest deadline the machine keeps.
    fn touch(&self, now_ms: u64) {
        let mut inner = self.inner.borrow_mut();
        inner.busy_until_ms = inner.busy_until_ms.max(now_ms + MACHINE_SETTLE_MS);
    }

    /// Stands every part that has been drawn as its motion says at `now_ms`, and commits. A
    /// part that was never drawn has no visual and nothing to stand.
    fn frame(&self, now_ms: u64, force_commit: bool) -> Result<()> {
        let scale = self.scale().factor();
        let mut inner = self.inner.borrow_mut();
        let anchor_opacity = if inner.is_anchor_hot || inner.is_dragging_anchor {
            1.0
        } else {
            ANCHOR_RESTING_OPACITY
        };
        let mut dirty = force_commit;
        for (slot, part) in SLOTS.iter().zip(&mut inner.parts) {
            let is_visible = part.presence.is_visible(now_ms);
            let frame = part.presence.frame(now_ms);
            let Some(visual) = part.visual.as_mut() else {
                continue;
            };
            if part.built.is_none() && !is_visible {
                dirty |= visual.release()?;
            }
            let opacity = match *slot {
                Slot::Anchor => frame.opacity * anchor_opacity,
                Slot::MicIndicator => {
                    frame.opacity * mic_dot_pulse_alpha(now_ms, self.is_reduced.get())
                }
                _ => frame.opacity,
            };
            dirty |= visual.show(opacity, frame.slide * scale)?;
        }
        if !dirty {
            return Ok(());
        }
        if let Some(device) = &inner.device {
            // SAFETY: commits this window's composition device, on its thread.
            unsafe { device.Commit()? };
        }
        Ok(())
    }

    /// Drops every cached DirectComposition visual and device so the next [`Self::repaint`]
    /// rebuilds them against a newly created `composition::Tree` (for example after GPU TDR).
    pub fn reset_surfaces(&self) {
        let mut inner = self.inner.borrow_mut();
        for part in &mut inner.parts {
            part.visual = None;
        }
        inner.device = None;
    }

    /// Draws the parts whose controls changed on `surfaces`, and stands them. The visuals are
    /// made the first time, in an order that keeps the pill above the rest.
    pub fn repaint(&self, surfaces: Surfaces<'_>, now_ms: u64) -> Result<()> {
        let scale = self.scale();
        let margin = scale.px(SHADOW_REACH + 2.0);
        let mut dirty = false;
        {
            let mut inner = self.inner.borrow_mut();
            if inner.device.is_none() {
                for part in &mut inner.parts {
                    part.visual = Some(PartVisual::new(surfaces.device, surfaces.parent)?);
                }
                inner.device = Some(surfaces.device.clone());
                dirty = true;
            }
        }
        for slot in SLOTS {
            let (group, rect) = {
                let inner = self.inner.borrow();
                let part = &inner.parts[slot_index(slot)];
                match &part.built {
                    Some(built) => (built.group, built.rect),
                    None => continue,
                }
            };
            let paint_rect = match self.host.view(|kit| kit.subtree_hint_rect(group)) {
                Some(hint) => {
                    let x = rect.x.min(hint.x);
                    let y = rect.y.min(hint.y);
                    let right = rect.right().max(hint.right());
                    let bottom = rect.bottom().max(hint.bottom());
                    Rect::new(x, y, right - x, bottom - y)
                }
                None => rect,
            };
            let mut inner = self.inner.borrow_mut();
            let part = &mut inner.parts[slot_index(slot)];
            let Some(visual) = part.visual.as_mut() else {
                continue;
            };
            dirty |= visual.paint(
                surfaces.device,
                &self.renderer,
                &self.host,
                group,
                px_rect(scale, paint_rect),
                margin,
            )?;
        }
        self.frame(now_ms, dirty)
    }

    /// Whether any part stands at `at` (client pixels) and takes the pointer: the pill only
    /// while it shows.
    pub fn hit(&self, at: (i32, i32)) -> bool {
        let scale = self.scale();
        let point = PxPoint { x: at.0, y: at.1 };
        let inner = self.inner.borrow();
        SLOTS.iter().any(|slot| {
            if *slot == Slot::MicIndicator {
                return false;
            }
            let part = &inner.parts[slot_index(*slot)];
            part.presence.is_shown()
                && part
                    .built
                    .as_ref()
                    .is_some_and(|built| px_rect(scale, built.rect).contains(point))
        })
    }

    /// The toast holds still while the pointer is over it.
    pub fn set_pointer_over_toast(&self, at: Option<(i32, i32)>) {
        let scale = self.scale();
        let over = at.is_some_and(|(x, y)| {
            self.inner.borrow().parts[slot_index(Slot::Toast)]
                .built
                .as_ref()
                .is_some_and(|built| px_rect(scale, built.rect).contains(PxPoint { x, y }))
        });
        self.inner.borrow_mut().toast_pointer_over = over;
    }

    // Messages.

    /// Hands a pointer message to the kit, which the window has found to be over the
    /// chrome or holding the pointer for it. The commands of what happened. A press on the
    /// anchor, and every message while it is held, are the anchor's and go no further.
    pub fn pointer(&self, msg: u32, wparam: WPARAM, lparam: LPARAM, now_ms: u64) -> Vec<Command> {
        debug_assert!(
            matches!(
                msg,
                WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK | WM_CAPTURECHANGED
            ) || msg == 0x02A3
        );
        if let Some(commands) = self.anchor_pointer(msg, lparam, now_ms) {
            return commands;
        }
        let handled = self.host.handle_message(msg, wparam, lparam);
        self.commands(handled.events)
    }

    /// The anchor's share of a pointer message, or None for a message that is not its.
    fn anchor_pointer(&self, msg: u32, lparam: LPARAM, now_ms: u64) -> Option<Vec<Command>> {
        let is_dragging = self.inner.borrow().is_dragging_anchor;
        let at = (
            i32::from(lparam.0 as u16 as i16),
            i32::from((lparam.0 >> 16) as u16 as i16),
        );
        let is_press = matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK);
        if is_press && !is_dragging && self.is_on_anchor(at) {
            self.inner.borrow_mut().is_dragging_anchor = true;
            // SAFETY: this thread's own window takes the pointer while the anchor is held.
            unsafe { SetCapture(self.hwnd) };
            let (x, width, toolbar) = self.anchor_pointer_place(at);
            self.touch(now_ms);
            toolbar.anchor_press(x, width, now_ms);
            self.after_toolbar(now_ms);
            return Some(vec![Command::AnchorMoved]);
        }
        if !is_dragging {
            return None;
        }
        match msg {
            WM_MOUSEMOVE => {
                let (x, width, toolbar) = self.anchor_pointer_place(at);
                self.touch(now_ms);
                toolbar.anchor_drag(x, width, now_ms);
                self.after_toolbar(now_ms);
                Some(vec![Command::AnchorMoved])
            }
            WM_LBUTTONUP => Some(self.end_anchor_drag(now_ms, true)),
            WM_CAPTURECHANGED => Some(self.end_anchor_drag(now_ms, false)),
            _ => Some(Vec::new()),
        }
    }

    /// The pointer's distance from the view's left edge and the view's width, in DIPs, and
    /// the machine they go to.
    fn anchor_pointer_place(&self, at: (i32, i32)) -> (f64, f64, Arc<Toolbar>) {
        let scale = self.scale();
        let inner = self.inner.borrow();
        (
            f64::from(scale.dip(at.0)),
            f64::from(scale.dip(inner.client.0)),
            inner.toolbar.clone(),
        )
    }

    /// The anchor is let go, or lost the pointer. A drag that moved it asks for its place to
    /// be saved.
    fn end_anchor_drag(&self, now_ms: u64, releases_capture: bool) -> Vec<Command> {
        let toolbar = {
            let mut inner = self.inner.borrow_mut();
            inner.is_dragging_anchor = false;
            inner.toolbar.clone()
        };
        if releases_capture {
            // SAFETY: gives back the capture this window took for the anchor. The capture
            // message it sends finds the drag over.
            let _ = unsafe { ReleaseCapture() };
        }
        self.touch(now_ms);
        let placed = toolbar.anchor_release(now_ms);
        self.after_toolbar(now_ms);
        let mut commands = vec![Command::AnchorMoved];
        commands.extend(placed.map(Command::AnchorPlaced));
        commands
    }

    pub fn is_capturing(&self) -> bool {
        self.host.is_capturing() || self.inner.borrow().is_dragging_anchor
    }

    /// Puts the anchor where a person last left it, as a fraction of the view's width.
    pub fn set_anchor(&self, fraction: f64) {
        let toolbar = self.inner.borrow().toolbar.clone();
        toolbar.set_anchor(fraction);
    }

    /// A key message while the keyboard is in the chrome.
    pub fn key(&self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> (bool, Vec<Command>) {
        let handled = self.host.handle_message(msg, wparam, lparam);
        let is_escape =
            wparam.0 == 0x1B && msg == windows::Win32::UI::WindowsAndMessaging::WM_KEYDOWN;
        let mut commands = self.commands(handled.events);
        if is_escape {
            if self.inner.borrow().popover.is_some() {
                self.close_popover();
                commands.push(Command::PopoverChanged(false));
            } else {
                commands.push(Command::LeavePill);
            }
            return (true, commands);
        }
        (handled.result.is_some(), commands)
    }

    /// Everything else the kit makes of a message of the window: focus, size, looks,
    /// automation. Its answer, if it gave one, and the commands of what happened.
    pub fn message(
        &self,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> (Option<LRESULT>, Vec<Command>) {
        let handled = self.host.handle_message(msg, wparam, lparam);
        (handled.result, self.commands(handled.events))
    }

    fn commands(&self, events: Vec<KitEvent>) -> Vec<Command> {
        let mut commands = Vec::new();
        for event in events {
            let KitEvent::Control { id, signal } = event else {
                continue;
            };
            if !matches!(
                signal,
                Signal::Invoked | Signal::Toggled(_) | Signal::ValueChanged(_)
            ) {
                continue;
            }
            let target = self.inner.borrow().targets.get(&id).cloned();
            let Some(target) = target else {
                continue;
            };
            self.command_of(target, id, signal, &mut commands);
        }
        commands
    }

    fn command_of(
        &self,
        target: Target,
        id: ControlId,
        signal: Signal,
        commands: &mut Vec<Command>,
    ) {
        match target {
            Target::Row(_, RowAction::Slide(field), _) => {
                if let Signal::ValueChanged(value) = signal {
                    commands.push(Command::Slide(field, value.round().max(0.0) as u32));
                }
            }
            Target::Row(_, RowAction::SlideVolume, _) => {
                if let Signal::ValueChanged(value) = signal {
                    commands.push(Command::Volume(value.round().max(0.0) as u32));
                }
            }
            Target::Pill(PillKind::Fullscreen) => commands.push(Command::ToggleFullscreen),
            Target::Pill(PillKind::Disconnect) => commands.push(Command::Disconnect),
            Target::Pill(PillKind::Agent) => commands.push(Command::AgentControl),
            Target::Pill(kind) => {
                let Some(popover) = kind.popover() else {
                    return;
                };
                let is_open = self.inner.borrow().popover.map(|(p, _)| p) == Some(popover);
                if is_open {
                    self.close_popover();
                    commands.push(Command::PopoverChanged(false));
                } else {
                    self.inner.borrow_mut().popover = Some((popover, id));
                    self.inner.borrow_mut().popover_sections.clear();
                    self.inner.borrow_mut().popover_scroll = 0.0;
                    self.inner.borrow_mut().popover_wheel = 0;
                    commands.push(Command::PopoverChanged(true));
                }
            }
            Target::Row(_, action, closes) => {
                if action != RowAction::None {
                    commands.push(Command::Row(action));
                }
                if closes {
                    self.close_popover();
                    commands.push(Command::PopoverChanged(false));
                }
            }
            Target::Card(action) => commands.push(Command::Card(action)),
            Target::Scroll(direction) => {
                self.scroll_popover(direction);
                // The popover is built again: the window refreshes the chrome.
                commands.push(Command::PopoverChanged(true));
            }
            Target::Anchor => commands.push(Command::PeekPill),
            Target::ToastAction(index) => commands.push(Command::ToastAction(index)),
            Target::ToastClose => commands.push(Command::DismissToast),
            Target::CopyDiagnostics => commands.push(Command::CopyDiagnostics),
        }
    }

    /// Opens the popover of `popover`, which keeps the pill shown while it is open, as a
    /// toast's action does.
    pub fn open_popover(&self, popover: Popover) {
        let anchor = self.inner.borrow().pill.as_ref().and_then(|pill| {
            pill.buttons
                .iter()
                .find(|(kind, ..)| kind.popover() == Some(popover))
                .map(|(_, id, _)| *id)
        });
        if let Some(id) = anchor {
            let mut inner = self.inner.borrow_mut();
            inner.popover = Some((popover, id));
            inner.popover_sections.clear();
            inner.popover_scroll = 0.0;
            inner.popover_wheel = 0;
        }
    }

    /// Pages the popover: a page on, or the page before.
    fn scroll_popover(&self, direction: Scroll) {
        let moved = self
            .inner
            .borrow()
            .popover_page
            .as_ref()
            .and_then(|page| page.page_delta(direction == Scroll::Down));
        if let Some(scroll) = moved {
            let mut inner = self.inner.borrow_mut();
            inner.popover_scroll = scroll;
            inner.popover_sections.clear();
        }
    }

    /// The wheel turned while it may be over the open popover. None when it is not, so the
    /// picture takes the wheel; otherwise whether the menu moved.
    pub fn scroll_wheel(&self, delta: i16, at: (i32, i32)) -> Option<bool> {
        if !self.pointer_on_popover(at) {
            return None;
        }
        if self.is_capturing() {
            return Some(false);
        }
        let notches = {
            let mut inner = self.inner.borrow_mut();
            inner.popover_wheel = inner.popover_wheel.saturating_add(delta);
            let notches = inner.popover_wheel / 120;
            inner.popover_wheel -= notches * 120;
            notches
        };
        if notches == 0 {
            return Some(false);
        }
        let moved = self
            .inner
            .borrow()
            .popover_page
            .as_ref()
            .and_then(|page| page.scrolled(-(notches as isize)));
        if let Some(scroll) = moved {
            let mut inner = self.inner.borrow_mut();
            inner.popover_scroll = scroll;
            inner.popover_sections.clear();
            Some(true)
        } else {
            Some(false)
        }
    }

    fn pointer_on_popover(&self, at: (i32, i32)) -> bool {
        let scale = self.scale();
        let point = PxPoint { x: at.0, y: at.1 };
        let inner = self.inner.borrow();
        let part = &inner.parts[slot_index(Slot::Popover)];
        part.presence.is_shown()
            && part
                .built
                .as_ref()
                .is_some_and(|built| px_rect(scale, built.rect).contains(point))
    }

    pub fn close_popover(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.popover = None;
        inner.popover_scroll = 0.0;
        inner.popover_wheel = 0;
        inner.popover_page = None;
        inner.popover_sections.clear();
        inner.popover_rows.clear();
        inner.popover_labels.clear();
    }

    pub fn is_popover_open(&self) -> bool {
        self.inner.borrow().popover.is_some()
    }

    /// Whether the pill is shown, as the machine last said and one application's window
    /// allows.
    pub fn toolbar_is_shown(&self) -> bool {
        self.is_pill_shown()
    }

    /// Whether the pill showed or hid since this last answered, and which, for the session
    /// to be told: it holds its notice back while the pill is shown.
    pub fn take_toolbar_report(&self) -> Option<bool> {
        let events = self.inner.borrow().toolbar_events.clone();
        events
            .is_unreported
            .swap(false, Ordering::SeqCst)
            .then(|| self.is_pill_shown())
    }

    /// Which popover is open.
    pub fn open_popover_kind(&self) -> Option<Popover> {
        self.inner.borrow().popover.map(|(popover, _)| popover)
    }

    /// Tells the pill's machine whether a popover is open, which keeps the pill shown.
    pub fn set_popover_open(&self, is_open: bool, now_ms: u64) {
        let toolbar = self.inner.borrow().toolbar.clone();
        self.touch(now_ms);
        toolbar.interaction_open(is_open, now_ms);
        self.after_toolbar(now_ms);
    }

    /// The window shows one application's window from `now_ms` on, or no longer does.
    pub fn set_app_stream(&self, is_on: bool, now_ms: u64) {
        let events = {
            let mut inner = self.inner.borrow_mut();
            if inner.is_app_stream == is_on {
                return;
            }
            inner.is_app_stream = is_on;
            inner.model.is_app_stream = is_on;
            inner.toolbar_events.clone()
        };
        self.touch(now_ms);
        self.show_pill(now_ms);
        events.is_unreported.store(true, Ordering::SeqCst);
    }

    /// The keyboard is in the pill, by the chord.
    pub fn is_in_pill(&self) -> bool {
        self.inner.borrow().focus.is_inside()
    }

    /// The pill is pinned, by the chord or the tab of one application's window.
    pub fn is_pinned(&self) -> bool {
        self.inner.borrow().focus.is_pinned()
    }
}

pub(crate) fn prefers_reduced_motion() -> bool {
    let mut is_animating = windows::core::BOOL(1);
    // SAFETY: reads one BOOL into a live local.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(std::ptr::from_mut(&mut is_animating).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    read.is_ok() && !is_animating.as_bool()
}
