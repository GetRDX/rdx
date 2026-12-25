//! The session window's chrome that is not drawing: the pill's show and hide machine, which
//! controls the pill holds, what a state card offers, and the words a shell shows.
//!
//! [`card_actions`] is the one place that says which states may be tried again.
//! Timing arrives from the shell, so showing chrome never starts a clock or task.

use super::displays::{DisplayAvailability, DisplayList};
use super::events::InputState;
use super::session::{EndedReason, FailReason, SessionState};
use super::{AttemptReason, ShortcutKeys};
use rdx_words::app::{self, KeyboardKind, ModifierKey};
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

/// What a button of a state card does.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardAction {
    /// Ends a session that is still connecting and closes its window.
    Cancel,
    /// Starts the session again from its target.
    TryAgain,
    /// Clears the key this computer saved for the session's Tailscale host
    /// ([`ViewerSession::forget_host_key`](super::ViewerSession::forget_host_key)); the card
    /// then says what came of it and offers Try Again ([`forgetting_card_actions`]). A shell
    /// that cannot start the session again does not offer it.
    ForgetHostKey,
    /// Closes the window.
    Close,
}

/// The buttons of the card for `state`, in the order they are shown. Empty for a state
/// that shows no card (`Presenting`), one that shows only its sentence (`Recovering`), and
/// an end the person asked for, whose window closes.
///
/// A device that a host refused is never offered a retry: the states below that say so
/// offer `Close` alone. This is the only list of them. A new reason does not compile until
/// it is put on one side here, because the match names every reason and has no arm for the
/// rest.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn card_actions(state: SessionState) -> Vec<CardAction> {
    use CardAction::{Cancel, Close, ForgetHostKey, TryAgain};
    match state {
        SessionState::Connecting => vec![Cancel],
        SessionState::Presenting | SessionState::Recovering { .. } => Vec::new(),
        SessionState::Failed { reason } => match reason {
            // The host, or the tailnet, said that this device may not join: asking again
            // changes nothing, and a refused device is not invited to.
            FailReason::NotPermitted
            | FailReason::Unauthorized
            | FailReason::PairingNotAccepted
            | FailReason::DeviceNotOwned => vec![Close],
            // A Tailscale host did not prove the key this computer saved for it. Asking again
            // changes nothing until the person clears that key.
            FailReason::HostKeyMismatch | FailReason::HostKeysUnreadable => {
                vec![ForgetHostKey, Close]
            }
            // The keys are not read, so clearing one would mend nothing.
            FailReason::HostKeysUnprotected => vec![Close],
            // The host offers no Direct session; the card's sentence names the other viewer.
            FailReason::DirectUnavailable => vec![Close],
            // The host does not stream one application: asking again gets the same answer.
            FailReason::AppWindowUnavailable => vec![Close],
            FailReason::Attempt(reason) => match reason {
                AttemptReason::None
                | AttemptReason::HandshakeTimeout
                | AttemptReason::LivenessTimeout
                | AttemptReason::LossStorm
                | AttemptReason::DecodeFailure
                | AttemptReason::EncoderFailure
                | AttemptReason::NoVideo
                | AttemptReason::ClosedByPeer
                | AttemptReason::InternalError
                | AttemptReason::RateLimited
                | AttemptReason::Disabled
                | AttemptReason::SessionEnding
                | AttemptReason::RttTooHigh
                | AttemptReason::Unsupported
                | AttemptReason::BindFailed
                | AttemptReason::InvalidAnswer
                | AttemptReason::UserStopped
                | AttemptReason::Superseded
                | AttemptReason::AnswerTimeout
                | AttemptReason::InvalidOffer
                | AttemptReason::SocketError
                | AttemptReason::PathMtu
                | AttemptReason::NoHello
                | AttemptReason::TargetRefused
                | AttemptReason::InputStalled
                | AttemptReason::InputLimit => vec![TryAgain, Close],
            },
            FailReason::NoPresentation
            | FailReason::Busy
            | FailReason::Unreachable
            | FailReason::TailscaleUnavailable
            | FailReason::TailscaleNotRunning
            | FailReason::Protocol
            | FailReason::Internal
            | FailReason::NoBinding
            | FailReason::UnknownDevice
            | FailReason::ThisComputer
            | FailReason::NotPaired
            | FailReason::PairingStore
            | FailReason::TailscaleNotFound
            | FailReason::TailscaleRefused
            | FailReason::DeviceUnclear => vec![TryAgain, Close],
        },
        SessionState::Ended { reason } => match reason {
            EndedReason::Closed => Vec::new(),
            // The host took this device's access away, could not confirm it, or stopped
            // hosting over LAN: the same rule as for a refusal.
            EndedReason::AccessRemoved
            | EndedReason::AccessUnverified
            | EndedReason::LanHostingOff => vec![Close],
            EndedReason::HostEnded | EndedReason::HostStopped | EndedReason::SignalingLost => {
                vec![TryAgain, Close]
            }
        },
    }
}

/// A control of the pill, in the order the pill shows them.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillControl {
    Path,
    Quality,
    Keyboard,
    Clipboard,
    /// Mute, volume and the line that says why nothing plays, for a session that settled
    /// `audio`.
    Sound,
    /// Microphone toggle, Hold-to-Talk mode, input device selector, level meter, and status note,
    /// for a session that settled `microphone` (kept visible with setup note on `DriverMissing`).
    Microphone,
    Fullscreen,
    Disconnect,
    /// The host's displays by label, a mark on the one shown, and Next and Previous, for a
    /// session whose host lists two displays or more. It stands before `Fullscreen`.
    Display,
    /// The headed agent that drives the window ([`AgentPill`]): what it does, and the one
    /// press that undoes it, in [`super::agent_pill_words`]. It leads the pill.
    Agent,
}

/// Where the agent that drives a session window stands, for the pill's
/// [`PillControl::Agent`] (`docs/superpowers/specs/2026-10-17-agent-mcp-design.md`,
/// "Headed mode"). Only an app built with the headed agent ever has one to show.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentPill {
    /// The agent acts in the window; Stop lets go of it.
    Controlling,
    /// The window's owner used it, and the agent waits for Resume.
    Paused,
}

/// The controls the pill of a session holds. `has_clipboard` is whether the session settled
/// the `clipboard` feature and the shell has a clipboard to offer; `has_sound` whether it
/// settled `audio` and the shell plays sound; `displays` the session's
/// [`ViewerSession::displays`](super::ViewerSession::displays), which gives
/// [`PillControl::Display`] where the host settled `displays` and lists two or more;
/// `agent` where the headed agent drives the window, which gives [`PillControl::Agent`];
/// `has_microphone` whether the session settled `microphone` (including `DriverMissing`, so the
/// user still sees the setup note), placing [`PillControl::Microphone`] beside
/// [`PillControl::Sound`].
#[cfg_attr(
    feature = "bindings",
    uniffi::export(default(displays = None, agent = None, has_microphone = false))
)]
pub fn pill_controls(
    has_clipboard: bool,
    has_sound: bool,
    displays: Option<DisplayList>,
    agent: Option<AgentPill>,
    has_microphone: bool,
) -> Vec<PillControl> {
    use PillControl::{
        Agent, Clipboard, Disconnect, Display, Fullscreen, Keyboard, Microphone, Path, Quality,
        Sound,
    };
    // With one display there is nothing to choose.
    let has_choice = displays.is_some_and(|list| {
        list.availability == DisplayAvailability::Available && list.displays.len() >= 2
    });
    let mut controls = Vec::new();
    // What drives the window comes before anything else the pill offers.
    if agent.is_some() {
        controls.push(Agent);
    }
    controls.extend([Path, Quality, Keyboard]);
    if has_clipboard {
        controls.push(Clipboard);
    }
    if has_sound {
        controls.push(Sound);
    }
    if has_microphone {
        controls.push(Microphone);
    }
    if has_choice {
        controls.push(Display);
    }
    controls.extend([Fullscreen, Disconnect]);
    controls
}

/// Where the pill's machine reports. Events arrive in order, one at a time, without
/// its lock held, on whichever calling thread is delivering. They may arrive after
/// the call that caused them has returned. An implementation hands off and returns.
#[cfg_attr(feature = "bindings", uniffi::export(foreign))]
pub trait ToolbarEvents: Send + Sync {
    /// The pill is to be shown, or hidden. The shell animates; the machine decides.
    /// A new toolbar starts shown; `on_toolbar` reports changes only.
    fn on_toolbar(&self, is_shown: bool);
}

/// The pill's show and hide machine: one for each session window. It is fed the pointer
/// and the shell's monotonic time; it never takes key focus and never holds back input.
/// Every method may be called from any thread. Events arrive in order, one at a time,
/// on whichever calling thread is delivering, possibly after the call that caused them
/// has returned. Delivery holds no machine lock; a callback must return at once.
#[cfg_attr(feature = "bindings", derive(uniffi::Object))]
pub struct Toolbar {
    events: Arc<dyn ToolbarEvents>,
    machine: Mutex<ToolbarMachine>,
}

#[cfg_attr(feature = "bindings", uniffi::export)]
impl Toolbar {
    /// Makes a toolbar pinned for a session that has not presented yet.
    /// A new toolbar starts shown; `on_toolbar` reports changes only.
    #[cfg_attr(feature = "bindings", uniffi::constructor)]
    pub fn new(events: Arc<dyn ToolbarEvents>) -> Arc<Toolbar> {
        Arc::new(Toolbar {
            events,
            machine: Mutex::new(ToolbarMachine::new()),
        })
    }

    /// The pointer in points from the view's top-left corner. A held button prevents
    /// revealing a hidden pill and keeps a visible one up.
    /// Send a point outside the view's range to say that the pointer left the view.
    pub fn pointer(&self, x: f64, y: f64, width: f64, button_held: bool, now_ms: u64) {
        self.update(now_ms, |machine| {
            machine.pointer(x, y, width, button_held);
        });
    }

    /// The chord that pins and unpins the pill.
    pub fn toggle(&self, now_ms: u64) {
        self.update(now_ms, |machine| machine.toggled = !machine.toggled);
    }

    /// A menu command ran: the pill peeks unless a held button prevents its reveal.
    pub fn menu_command(&self, now_ms: u64) {
        self.update(now_ms, |machine| machine.peek = Some(machine.now));
    }

    /// Whether the session presents. The pill is pinned while it does not.
    pub fn presenting(&self, is_presenting: bool, now_ms: u64) {
        self.update(now_ms, |machine| {
            machine.presenting = is_presenting;
            if is_presenting && !machine.has_presented {
                machine.has_presented = true;
                machine.peek = Some(machine.now);
            }
        });
    }

    /// Advances the deadlines with the shell's monotonic time in milliseconds.
    pub fn tick(&self, now_ms: u64) {
        self.update(now_ms, |_| {});
    }

    /// The next monotonic timestamp in milliseconds at which [`Self::tick`] can change
    /// visibility, or None when idle (pinned, button held, hovering near the pill, or
    /// hidden with no dwell in progress). Allows shells to sleep with a one-shot timer
    /// instead of polling.
    pub fn next_tick_ms(&self) -> Option<u64> {
        self.lock().next_tick_ms()
    }

    /// The visible pill's bounds, in the same points as the pointer. Invalid bounds
    /// remove the hover area until the shell supplies valid bounds.
    /// Report the rectangle before or with the first shown state and keep it valid
    /// while hidden.
    pub fn pill_bounds(&self, left: f64, top: f64, width: f64, height: f64) {
        self.update(0, |machine| {
            machine.bounds = PillBounds::new(left, top, width, height);
        });
    }

    /// A click reached the remote desktop. Pins still keep the pill up.
    pub fn desktop_click(&self, now_ms: u64) {
        self.update(now_ms, |machine| {
            machine.peek = None;
            machine.dwell = None;
            if !machine.pinned() {
                machine.show(false);
                machine.away = None;
            }
        });
    }

    /// Whether a pill popover or menu is open.
    pub fn interaction_open(&self, is_open: bool, now_ms: u64) {
        self.update(now_ms, |machine| machine.interaction_open = is_open);
    }

    /// The top edge of the anchor, in the same points as the pointer: the top of the safe
    /// area, under a camera housing in full screen, and 0 in a window.
    pub fn anchor_top(&self, top: f64) {
        self.update(0, |machine| {
            if top.is_finite() {
                machine.anchor_top = top;
            }
        });
    }

    /// Where the anchor stands, as a fraction of the view's width: 0.5 is the centre. A
    /// shell lays the anchor and the pill out from it with [`pill_anchor_frame`] and
    /// [`pill_left`].
    pub fn anchor(&self) -> f64 {
        self.lock().anchor
    }

    /// Puts the anchor where a person last left it. A value that is not a fraction from 0
    /// to 1 is the centre.
    pub fn set_anchor(&self, fraction: f64) {
        self.update(0, |machine| machine.anchor = anchor_fraction(fraction));
    }

    /// Whether the anchor is to be shown: while the session presents.
    pub fn is_anchor_shown(&self) -> bool {
        self.lock().presenting
    }

    /// Updates whether the viewer microphone is currently live (`MicUiState::Active`), so the
    /// hidden-pill top-edge anchor chevron renders a persistent pulsing red dot.
    pub fn set_mic_active(&self, active: bool) {
        self.lock().mic_active_indicator = active;
    }

    /// Whether the top-edge anchor chevron must show the persistent live-microphone indicator
    /// (true whenever the microphone is ON, even while the toolbar pill is hidden).
    pub fn mic_active_indicator(&self) -> bool {
        self.lock().mic_active_indicator
    }

    /// The primary button went down on the anchor, at `x` points from the view's left edge.
    /// The pill shows at once and stays while the anchor is held. The press is the
    /// shell's: nothing of it goes to the remote desktop.
    pub fn anchor_press(&self, x: f64, width: f64, now_ms: u64) {
        self.update(now_ms, |machine| {
            if x.is_finite() && width.is_finite() && width > 0.0 {
                machine.grip = Some(x - anchor_centre(width, machine.anchor));
                machine.anchor_moved = false;
            }
        });
    }

    /// The held anchor follows the pointer along the top edge, by the point it was gripped
    /// at, and stays whole inside the view.
    pub fn anchor_drag(&self, x: f64, width: f64, now_ms: u64) {
        self.update(now_ms, |machine| {
            let Some(grip) = machine.grip else {
                return;
            };
            if !(x.is_finite() && width.is_finite() && width > 0.0) {
                return;
            }
            let fraction = anchor_centre(width, (x - grip) / width) / width;
            if fraction != machine.anchor {
                machine.anchor = fraction;
                machine.anchor_moved = true;
            }
        });
    }

    /// The anchor was let go. The place to save when the drag moved it, or None when it did
    /// not move or was not held.
    pub fn anchor_release(&self, now_ms: u64) -> Option<f64> {
        self.update(now_ms, |machine| {
            let was_held = machine.grip.take().is_some();
            let moved = std::mem::take(&mut machine.anchor_moved);
            (was_held && moved).then_some(machine.anchor)
        })
    }
}

/// The anchor's rectangle, in points from the view's top left.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnchorFrame {
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
}

/// The anchor's size, in points.
const ANCHOR_WIDTH: f64 = 28.0;
const ANCHOR_HEIGHT: f64 = 14.0;
/// How far a pill that follows its anchor keeps from the view's sides.
const PILL_SIDE_MARGIN: f64 = 8.0;
/// Where an anchor that was never moved stands.
const ANCHOR_CENTRE: f64 = 0.5;

/// A saved place, or the centre for anything that is not a fraction from 0 to 1.
fn anchor_fraction(fraction: f64) -> f64 {
    if (0.0..=1.0).contains(&fraction) {
        fraction
    } else {
        ANCHOR_CENTRE
    }
}

/// The anchor's centre in a view `width` points wide: at `fraction` of it, kept far enough
/// from the sides that the whole anchor shows, and the view's centre when it is narrower
/// than the anchor.
fn anchor_centre(width: f64, fraction: f64) -> f64 {
    if !(width.is_finite() && width > 0.0) {
        return 0.0;
    }
    if width <= ANCHOR_WIDTH {
        return width / 2.0;
    }
    let half = ANCHOR_WIDTH / 2.0;
    let wanted = if fraction.is_finite() {
        fraction * width
    } else {
        width / 2.0
    };
    wanted.clamp(half, width - half)
}

/// Where the anchor stands at the top edge, `top` points from the view's top.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn pill_anchor_frame(view_width: f64, top: f64, fraction: f64) -> AnchorFrame {
    AnchorFrame {
        left: anchor_centre(view_width, anchor_fraction(fraction)) - ANCHOR_WIDTH / 2.0,
        top,
        width: ANCHOR_WIDTH,
        height: ANCHOR_HEIGHT,
    }
}

/// The pill's left edge: centred on its anchor, and 8 points from a side it would pass. A
/// pill wider than that allows is centred in the view.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn pill_left(view_width: f64, pill_width: f64, fraction: f64) -> f64 {
    if !(view_width.is_finite() && pill_width.is_finite()) {
        return 0.0;
    }
    let centre = anchor_centre(view_width, anchor_fraction(fraction));
    let lowest = PILL_SIDE_MARGIN;
    let highest = view_width - PILL_SIDE_MARGIN - pill_width;
    if !highest.is_finite() || highest < lowest {
        let centred = (view_width - pill_width) / 2.0;
        return if centred.is_finite() { centred } else { 0.0 };
    }
    let raw = centre - pill_width / 2.0;
    if !raw.is_finite() {
        return lowest;
    }
    raw.clamp(lowest, highest)
}

/// What VoiceOver or Narrator says of the anchor.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn pill_anchor_label() -> String {
    "Show toolbar".to_owned()
}

/// What VoiceOver or Narrator says of the tab on the top edge of one application's window,
/// which shows the pill or, while it shows, hides it.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn pill_tab_label(is_open: bool) -> String {
    if is_open {
        "Hide toolbar".to_owned()
    } else {
        pill_anchor_label()
    }
}

/// What the pill of one application's window says, in words beside its icon and to VoiceOver
/// or Narrator, for its way out ([`PillControl::Disconnect`]), which ends the stream. A
/// desktop session's says [`pill_label`]'s word.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn pill_end_stream_label() -> String {
    "End stream".to_owned()
}

impl Toolbar {
    fn lock(&self) -> std::sync::MutexGuard<'_, ToolbarMachine> {
        self.machine
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn update<R>(&self, now_ms: u64, change: impl FnOnce(&mut ToolbarMachine) -> R) -> R {
        let result = {
            let mut machine = self.lock();
            machine.now = machine.now.max(now_ms);
            let result = change(&mut machine);
            machine.reconcile();
            result
        };
        self.dispatch();
        result
    }

    fn dispatch(&self) {
        {
            let mut machine = self
                .machine
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if machine.dispatching {
                return;
            }
            machine.dispatching = true;
        }
        loop {
            let event = {
                let mut machine = self
                    .machine
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let event = machine.pending.pop_front();
                if event.is_none() {
                    machine.dispatching = false;
                }
                event
            };
            let Some(shown) = event else {
                return;
            };
            // Reentry queues behind this callback without waiting for it or taking its lock.
            // A panicking callback loses this event: the state is already recorded, so it
            // is not repeated. There is no log sink to report it. An escaped unwind would
            // leave dispatching set and silence the toolbar for good.
            let _ = catch_unwind(AssertUnwindSafe(|| self.events.on_toolbar(shown)));
        }
    }
}

#[derive(Clone, Copy)]
struct PillBounds {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl PillBounds {
    fn new(left: f64, top: f64, width: f64, height: f64) -> Option<Self> {
        let right = left + width;
        let bottom = top + height;
        if ![left, top, right, bottom, width, height]
            .iter()
            .all(|value| value.is_finite())
            || width <= 0.0
            || height <= 0.0
        {
            return None;
        }
        Some(Self {
            left,
            top,
            right,
            bottom,
        })
    }

    fn near(self, x: f64, y: f64) -> bool {
        x >= self.left - 24.0
            && x <= self.right + 24.0
            && y >= self.top - 24.0
            && y <= self.bottom + 24.0
    }
}

struct ToolbarMachine {
    now: u64,
    shown: bool,
    presenting: bool,
    has_presented: bool,
    toggled: bool,
    interaction_open: bool,
    button_held: bool,
    pointer: Option<(f64, f64)>,
    bounds: Option<PillBounds>,
    dwell: Option<u64>,
    away: Option<u64>,
    peek: Option<u64>,
    pending: VecDeque<bool>,
    dispatching: bool,
    /// Where the anchor stands, as a fraction of the view's width.
    anchor: f64,
    anchor_top: f64,
    /// The pointer is over the anchor, which shows.
    over_anchor: bool,
    /// While the anchor is held: how far right of its centre it was gripped.
    grip: Option<f64>,
    anchor_moved: bool,
    /// Persistent indicator for the hidden-pill top-edge anchor chevron while mic is ON.
    mic_active_indicator: bool,
}

impl ToolbarMachine {
    fn new() -> Self {
        Self {
            now: 0,
            shown: true,
            presenting: false,
            has_presented: false,
            toggled: false,
            interaction_open: false,
            button_held: false,
            pointer: None,
            bounds: None,
            dwell: None,
            away: None,
            peek: None,
            pending: VecDeque::new(),
            dispatching: false,
            anchor: ANCHOR_CENTRE,
            anchor_top: 0.0,
            over_anchor: false,
            grip: None,
            anchor_moved: false,
            mic_active_indicator: false,
        }
    }

    fn pinned(&self) -> bool {
        !self.presenting || self.toggled || self.interaction_open || self.grip.is_some()
    }

    fn near(&self) -> bool {
        let near_pill = match (self.bounds, self.pointer) {
            (Some(bounds), Some((x, y))) => bounds.near(x, y),
            (None, _) | (_, None) => false,
        };
        near_pill || self.over_anchor
    }

    fn pointer(&mut self, x: f64, y: f64, width: f64, button_held: bool) {
        self.button_held = button_held;
        let valid = [x, y, width].iter().all(|value| value.is_finite())
            && width > 0.0
            && x >= 0.0
            && x <= width
            && y >= 0.0;
        self.pointer = valid.then_some((x, y));
        self.over_anchor = valid && self.presenting && {
            let frame = pill_anchor_frame(width, self.anchor_top, self.anchor);
            x >= frame.left
                && x <= frame.left + frame.width
                && y >= frame.top
                && y <= frame.top + frame.height
        };
        let half_band = 160.0_f64.max(width * 0.2);
        let band_center =
            (self.anchor * width).clamp(half_band, (width - half_band).max(half_band));
        let in_band = valid && y <= 2.0 && (x - band_center).abs() <= half_band;
        if !self.shown && !button_held && in_band {
            self.dwell.get_or_insert(self.now);
        } else {
            self.dwell = None;
        }
    }

    fn reconcile(&mut self) {
        if self.pinned() {
            self.away = None;
            if !self.button_held {
                self.show(true);
            }
            return;
        }
        if self.button_held || (self.shown && self.near()) {
            self.away = None;
            return;
        }
        let peeking = self.peek.is_some_and(|start| self.now - start < 4000);
        let rested = self.dwell.is_some_and(|start| self.now - start >= 80);
        // The anchor reveals at once: it is there to be aimed at, not passed over.
        if peeking || rested || self.over_anchor {
            self.show(true);
            if rested {
                self.dwell = None;
            }
        }
        if self.shown {
            if self.near() {
                self.away = None;
            } else {
                let away = *self.away.get_or_insert(self.now);
                if !peeking && self.now - away >= 600 {
                    self.show(false);
                    self.away = None;
                }
            }
        }
    }

    fn show(&mut self, shown: bool) {
        if self.shown != shown {
            self.shown = shown;
            self.pending.push_back(shown);
        }
    }

    fn next_tick_ms(&self) -> Option<u64> {
        if self.pinned() || self.button_held || (self.shown && self.near()) {
            return None;
        }
        let dwell_at = if !self.shown {
            self.dwell.map(|start| start.saturating_add(80))
        } else {
            None
        };
        let hide_at = if self.shown {
            let away_at = self.away.unwrap_or(self.now).saturating_add(600);
            let at = match self.peek {
                Some(start) if self.now < start.saturating_add(4000) => {
                    start.saturating_add(4000).max(away_at)
                }
                _ => away_at,
            };
            Some(at)
        } else {
            None
        };
        match (dwell_at, hide_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }
}

/// The pill's hint for an input state, such as "View only · This is your device". While
/// controlling it names the release chord of `shortcut_keys`, the session's own
/// ([`ViewerSession::shortcut_keys`](super::ViewerSession::shortcut_keys)), by the modifier
/// names of `keyboard`: "Ctrl+Alt+Shift+Escape" on Windows, "Control+Option+Shift+Escape" on
/// an Apple keyboard. A shell holds no string of its own.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn pill_hint_for(
    input: InputState,
    is_this_device: bool,
    shortcut_keys: ShortcutKeys,
    keyboard: KeyboardKind,
) -> Option<String> {
    let hint = match input {
        InputState::ViewOnly if is_this_device => "View only · This is your device".to_owned(),
        InputState::ViewOnly => "View only".to_owned(),
        InputState::Released => "Click or Tab to the desktop to control".to_owned(),
        InputState::Controlling => {
            let chord = release_chord(shortcut_keys, keyboard);
            format!("Controlling · Escape goes remote · {chord} releases")
        }
        InputState::Paused => "Input paused".to_owned(),
    };
    Some(hint)
}

/// The keys that give input up under `keys`, as `keyboard` names them. Windows keeps the
/// short name of Control that its keyboards print.
fn release_chord(keys: ShortcutKeys, keyboard: KeyboardKind) -> String {
    let control = match keyboard {
        KeyboardKind::Apple => app::modifier(keyboard, ModifierKey::Control),
        KeyboardKind::Windows => "Ctrl",
    };
    let alt = app::modifier(keyboard, ModifierKey::Alt);
    let shift = app::modifier(keyboard, ModifierKey::Shift);
    let held: &[&str] = match keys {
        ShortcutKeys::Standard => &[control, alt, shift],
        ShortcutKeys::ControlAlt => &[control, alt],
        ShortcutKeys::ControlShift => &[control, shift],
        ShortcutKeys::AltShift => &[alt, shift],
    };
    format!("{}+Escape", held.join("+"))
}

/// The buttons of the card of a session that failed at a saved host key, once the person's
/// [`CardAction::ForgetHostKey`] came to `forgetting`: Try Again once no saved key stands in
/// the way, so that joining the host again, which saves the key that answers, is a step of
/// its own; the button again where nothing was cleared. Close with either.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn forgetting_card_actions(forgetting: super::HostKeyForgetting) -> Vec<CardAction> {
    let again = match forgetting {
        super::HostKeyForgetting::Cleared { .. } => CardAction::TryAgain,
        super::HostKeyForgetting::NotCleared { .. } => CardAction::ForgetHostKey,
    };
    vec![again, CardAction::Close]
}

/// The first line of the card for `state`, where it is not the sentence
/// [`ViewerSession::told`](super::ViewerSession::told) gives: "Connecting to <name>…",
/// "Reconnecting…". `device_name` is shown and goes nowhere else.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn card_title(state: SessionState, device_name: String) -> Option<String> {
    match state {
        SessionState::Connecting => Some(format!("Connecting to {device_name}…")),
        SessionState::Recovering { .. } => Some("Reconnecting…".to_owned()),
        SessionState::Presenting | SessionState::Failed { .. } | SessionState::Ended { .. } => None,
    }
}

/// What VoiceOver or Narrator says of a control of the pill, with its state where it has
/// one ("Swap Control and Command, on"). For [`PillControl::Agent`], `is_on` is whether the
/// agent acts ([`AgentPill::Controlling`]) rather than waits.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn pill_label(control: PillControl, is_on: bool) -> Option<String> {
    let label = match control {
        PillControl::Path => "Connection path",
        PillControl::Quality => "Quality",
        PillControl::Keyboard => "Keyboard",
        PillControl::Clipboard => "Clipboard",
        PillControl::Sound => rdx_words::audio::SOUND,
        PillControl::Microphone => return Some(switch_label(rdx_words::mic::MICROPHONE, is_on)),
        PillControl::Fullscreen => return Some(switch_label("Fullscreen", is_on)),
        PillControl::Disconnect => "Disconnect",
        PillControl::Display => crate::displays::words::TITLE,
        PillControl::Agent => {
            let state = if is_on {
                AgentPill::Controlling
            } else {
                AgentPill::Paused
            };
            let words = super::agent_pill_words(state);
            return Some(format!("{}, {}", words.text, words.action));
        }
    };
    Some(label.to_owned())
}

/// The reason sentence of a card. `reported` is what the session was told, and
/// `elapsed_ms` is how long the state has been shown. `display_target` fills the update
/// command; an absent target or one requiring shell-specific quoting leaves `<name>`.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn card_sentence(
    state: SessionState,
    elapsed_ms: u64,
    media_inside_tailscale: bool,
    reported: Option<String>,
    display_target: String,
) -> Option<String> {
    match state {
        SessionState::Connecting => reported,
        SessionState::Presenting => None,
        SessionState::Recovering { reason } => {
            if elapsed_ms < 2000 {
                None
            } else {
                attempt_card_sentence(reason, media_inside_tailscale, reported)
            }
        }
        SessionState::Failed {
            reason: FailReason::DirectUnavailable,
        } => {
            let target = (!display_target.is_empty()
                && !display_target.starts_with('-')
                && display_target.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':')
                }))
            .then_some(display_target.as_str());
            Some(rdx_words::direct_unavailable_for_app(target))
        }
        SessionState::Failed {
            reason: FailReason::Attempt(reason),
        } => attempt_card_sentence(reason, media_inside_tailscale, reported),
        SessionState::Failed { reason } => {
            reported.or_else(|| crate::told::failed(reason, media_inside_tailscale))
        }
        SessionState::Ended {
            reason: EndedReason::Closed,
        } => None,
        SessionState::Ended { reason } => reported.or_else(|| ended_sentence(reason)),
    }
}

fn attempt_card_sentence(
    reason: AttemptReason,
    media_inside_tailscale: bool,
    reported: Option<String>,
) -> Option<String> {
    if reason == AttemptReason::TargetRefused {
        return attempt_sentence(reason, media_inside_tailscale);
    }
    reported.or_else(|| attempt_sentence(reason, media_inside_tailscale))
}

fn attempt_sentence(reason: AttemptReason, media_inside_tailscale: bool) -> Option<String> {
    let sentence = match reason {
        AttemptReason::None => "The media attempt ended without a reason.",
        AttemptReason::RateLimited => "The media attempt was rate limited.",
        AttemptReason::SessionEnding => "The media attempt ended with the session.",
        AttemptReason::UserStopped => "The media attempt was stopped.",
        AttemptReason::Superseded => "The media attempt was replaced.",
        AttemptReason::RttTooHigh => "The network delay is too high.",
        AttemptReason::TargetRefused => {
            "The host could not set up the connection for this session. Close the session and \
             connect again."
        }
        AttemptReason::HandshakeTimeout
        | AttemptReason::LivenessTimeout
        | AttemptReason::LossStorm
        | AttemptReason::DecodeFailure
        | AttemptReason::EncoderFailure
        | AttemptReason::NoVideo
        | AttemptReason::ClosedByPeer
        | AttemptReason::InternalError
        | AttemptReason::Disabled
        | AttemptReason::Unsupported
        | AttemptReason::BindFailed
        | AttemptReason::InvalidAnswer
        | AttemptReason::AnswerTimeout
        | AttemptReason::InvalidOffer
        | AttemptReason::SocketError
        | AttemptReason::PathMtu
        | AttemptReason::NoHello
        | AttemptReason::InputStalled
        | AttemptReason::InputLimit => return crate::told::attempt(reason, media_inside_tailscale),
    };
    Some(sentence.to_owned())
}

fn ended_sentence(reason: EndedReason) -> Option<String> {
    let sentence = match reason {
        EndedReason::Closed => return None,
        EndedReason::HostEnded => "The host ended the session.",
        EndedReason::HostStopped => "The host stopped.",
        EndedReason::AccessRemoved => "The host reported that this device's access was removed.",
        EndedReason::AccessUnverified => {
            "That host could not confirm this device's access and ended the session. Nothing was taken away from this device."
        }
        EndedReason::LanHostingOff => {
            "That host turned LAN hosting off and ended the session. The pairing with that host is kept."
        }
        EndedReason::SignalingLost => "The connection to the host was lost.",
    };
    Some(sentence.to_owned())
}

/// A command reached through a pill control.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillCommand {
    ModifierSwap,
    LocalPointer,
    RemotePointer,
    SendKeys,
    /// The session's clipboard sync, a switch.
    SyncClipboard,
    CancelClipboard,
    AllowClipboardAccess,
    KeepMediaInsideTailscale,
    ShowStatistics,
}

/// A command's spoken label, including the switch state where it has one.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn pill_command_label(command: PillCommand, is_on: bool) -> String {
    let label = match command {
        PillCommand::ModifierSwap => app::MODIFIER_SWAP,
        PillCommand::LocalPointer => app::LOCAL_POINTER,
        PillCommand::RemotePointer => app::REMOTE_POINTER,
        PillCommand::KeepMediaInsideTailscale => app::KEEP_MEDIA_INSIDE_TAILSCALE,
        PillCommand::ShowStatistics => app::SHOW_STATISTICS,
        PillCommand::SyncClipboard => app::CLIPBOARD_SYNC,
        PillCommand::SendKeys => return "Send Keys".to_owned(),
        PillCommand::CancelClipboard => return "Cancel Clipboard".to_owned(),
        PillCommand::AllowClipboardAccess => return "Allow Clipboard Access".to_owned(),
    };
    switch_label(label, is_on)
}

fn switch_label(label: &str, is_on: bool) -> String {
    format!("{label}, {}", if is_on { "on" } else { "off" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::{AttemptReason, DisplayAvailability, HostDisplay};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Events(Mutex<Vec<bool>>);

    impl ToolbarEvents for Events {
        fn on_toolbar(&self, is_shown: bool) {
            self.0.lock().unwrap().push(is_shown);
        }
    }

    impl Events {
        fn recorded(&self) -> Vec<bool> {
            self.0.lock().unwrap().clone()
        }
    }

    fn toolbar() -> (Arc<Toolbar>, Arc<Events>) {
        let events = Arc::new(Events::default());
        let toolbar = Toolbar::new(events.clone());
        toolbar.pill_bounds(350.0, 8.0, 300.0, 36.0);
        (toolbar, events)
    }

    fn failed(reason: FailReason) -> SessionState {
        SessionState::Failed { reason }
    }

    fn ended(reason: EndedReason) -> SessionState {
        SessionState::Ended { reason }
    }

    #[test]
    fn constructing_a_toolbar_delivers_no_event() {
        let events = Arc::new(Events::default());
        let _toolbar = Toolbar::new(events.clone());
        assert!(events.recorded().is_empty());
    }

    #[test]
    fn first_presentation_and_menu_commands_peek_for_four_seconds() {
        let (toolbar, events) = toolbar();
        assert!(events.recorded().is_empty());
        toolbar.presenting(true, 100);
        toolbar.presenting(true, 200);
        toolbar.tick(4099);
        assert!(events.recorded().is_empty());
        toolbar.tick(4100);
        assert_eq!(events.recorded(), [false]);
        toolbar.menu_command(5000);
        toolbar.tick(8999);
        assert_eq!(events.recorded(), [false, true]);
        toolbar.tick(9000);
        assert_eq!(events.recorded(), [false, true, false]);
    }

    #[test]
    fn only_a_rest_in_the_central_top_band_reveals_the_pill() {
        for (width, outside, inside) in [(1000.0, 299.0, 300.0), (400.0, 39.0, 40.0)] {
            let (toolbar, events) = toolbar();
            toolbar.presenting(true, 0);
            toolbar.tick(4000);
            toolbar.pointer(outside, 2.0, width, false, 5000);
            toolbar.tick(5100);
            toolbar.pointer(inside, 2.1, width, false, 5200);
            toolbar.tick(5300);
            assert_eq!(events.recorded(), [false]);
            toolbar.pointer(inside, 2.0, width, false, 5400);
            toolbar.tick(5479);
            assert_eq!(events.recorded(), [false]);
            toolbar.tick(5480);
            assert_eq!(events.recorded(), [false, true]);
        }
    }

    #[test]
    fn leaving_the_band_or_holding_a_button_restarts_the_reveal_dwell() {
        let (toolbar, events) = toolbar();
        toolbar.presenting(true, 0);
        toolbar.tick(4000);
        // In the band, beside the anchor at the centre, which reveals without a rest.
        toolbar.pointer(600.0, 0.0, 1000.0, false, 5000);
        toolbar.pointer(600.0, 3.0, 1000.0, false, 5079);
        toolbar.pointer(600.0, 0.0, 1000.0, false, 5080);
        toolbar.tick(5159);
        assert_eq!(events.recorded(), [false]);
        toolbar.pointer(600.0, 0.0, 1000.0, true, 5160);
        toolbar.tick(6000);
        assert_eq!(events.recorded(), [false]);
        toolbar.pointer(600.0, 0.0, 1000.0, false, 6100);
        toolbar.tick(6179);
        assert_eq!(events.recorded(), [false]);
        toolbar.tick(6180);
        assert_eq!(events.recorded(), [false, true]);
    }

    #[test]
    fn pill_bounds_and_the_twenty_four_point_margin_delay_fading() {
        let (toolbar, events) = toolbar();
        toolbar.presenting(true, 0);
        toolbar.pointer(326.0, 68.0, 1000.0, false, 3900);
        toolbar.tick(5000);
        assert!(events.recorded().is_empty());
        toolbar.pointer(325.0, 68.0, 1000.0, false, 5100);
        toolbar.tick(5699);
        assert!(events.recorded().is_empty());
        toolbar.pointer(674.0, 68.0, 1000.0, false, 5699);
        toolbar.tick(6000);
        assert!(events.recorded().is_empty());
        toolbar.pointer(675.0, 68.0, 1000.0, false, 6100);
        toolbar.tick(6699);
        assert!(events.recorded().is_empty());
        toolbar.tick(6700);
        assert_eq!(events.recorded(), [false]);
    }

    #[test]
    fn a_held_drag_keeps_a_visible_pill_but_does_not_reveal_a_hidden_one() {
        let (toolbar, events) = toolbar();
        toolbar.presenting(true, 0);
        toolbar.pointer(500.0, 500.0, 1000.0, true, 3900);
        toolbar.tick(9000);
        assert!(events.recorded().is_empty());
        toolbar.pointer(500.0, 500.0, 1000.0, false, 9100);
        toolbar.tick(9699);
        assert!(events.recorded().is_empty());
        toolbar.tick(9700);
        toolbar.pointer(500.0, 0.0, 1000.0, true, 9800);
        toolbar.tick(12000);
        assert_eq!(events.recorded(), [false]);
        toolbar.menu_command(12100);
        toolbar.tick(16000);
        assert_eq!(events.recorded(), [false]);
        toolbar.toggle(16100);
        toolbar.tick(16999);
        assert_eq!(events.recorded(), [false]);
        toolbar.pointer(500.0, 500.0, 1000.0, false, 17000);
        assert_eq!(events.recorded(), [false, true]);
    }

    /// Presenting, past the first peek, with the pill hidden.
    fn hidden_toolbar() -> (Arc<Toolbar>, Arc<Events>) {
        let (toolbar, events) = toolbar();
        toolbar.presenting(true, 0);
        toolbar.tick(4000);
        assert_eq!(events.recorded(), [false]);
        (toolbar, events)
    }

    #[test]
    fn hovering_the_anchor_reveals_the_pill_at_once_and_leaving_both_hides_it() {
        let (toolbar, events) = hidden_toolbar();
        // A held button over the anchor is a drag that belongs to the remote desktop.
        toolbar.pointer(500.0, 7.0, 1000.0, true, 5000);
        toolbar.tick(6000);
        assert_eq!(events.recorded(), [false]);
        // Outside the anchor's 28 x 14 points, and below the 2 pt band: nothing.
        toolbar.pointer(485.0, 7.0, 1000.0, false, 6100);
        toolbar.pointer(500.0, 15.0, 1000.0, false, 6100);
        toolbar.tick(7000);
        assert_eq!(events.recorded(), [false]);
        toolbar.pointer(487.0, 13.0, 1000.0, false, 7100);
        assert_eq!(events.recorded(), [false, true], "no rest is needed");
        toolbar.tick(9000);
        assert_eq!(events.recorded(), [false, true], "the anchor keeps it");
        toolbar.pointer(500.0, 500.0, 1000.0, false, 9100);
        toolbar.tick(9699);
        assert_eq!(events.recorded(), [false, true]);
        toolbar.tick(9700);
        assert_eq!(events.recorded(), [false, true, false]);
    }

    #[test]
    fn the_anchor_is_hovered_where_it_was_placed_and_never_while_not_presenting() {
        let (toolbar, events) = hidden_toolbar();
        toolbar.set_anchor(0.2);
        toolbar.anchor_top(30.0);
        toolbar.pointer(500.0, 37.0, 1000.0, false, 5000);
        toolbar.pointer(200.0, 7.0, 1000.0, false, 5000);
        toolbar.tick(6000);
        assert_eq!(events.recorded(), [false]);
        toolbar.pointer(200.0, 37.0, 1000.0, false, 6100);
        assert_eq!(events.recorded(), [false, true]);
        assert!(toolbar.is_anchor_shown());
        toolbar.presenting(false, 7000);
        assert!(!toolbar.is_anchor_shown());
        let (connecting, _) = self::toolbar();
        assert!(!connecting.is_anchor_shown());
    }

    #[test]
    fn dragging_moves_the_anchor_by_its_grip_within_the_view_and_reports_only_a_move() {
        let (toolbar, events) = hidden_toolbar();
        assert_eq!(toolbar.anchor(), 0.5);
        // A press and release that did not move places nothing, and a drag that was never
        // pressed moves nothing.
        toolbar.anchor_drag(300.0, 1000.0, 5000);
        assert_eq!(toolbar.anchor(), 0.5);
        toolbar.anchor_press(505.0, 1000.0, 5000);
        assert_eq!(events.recorded(), [false, true], "a press shows the pill");
        assert_eq!(toolbar.anchor_release(5100), None);
        // The point grabbed 5 points right of the anchor's centre stays under the pointer.
        toolbar.anchor_press(505.0, 1000.0, 6000);
        toolbar.anchor_drag(305.0, 1000.0, 6100);
        assert_eq!(toolbar.anchor(), 0.3);
        toolbar.tick(9000);
        assert_eq!(events.recorded(), [false, true], "a drag keeps the pill up");
        // The anchor stays whole inside the view: its centre 14 points from either side.
        toolbar.anchor_drag(-100.0, 1000.0, 9100);
        assert_eq!(toolbar.anchor(), 0.014);
        toolbar.anchor_drag(2000.0, 1000.0, 9200);
        assert_eq!(toolbar.anchor(), 0.986);
        toolbar.anchor_drag(f64::NAN, 1000.0, 9300);
        toolbar.anchor_drag(500.0, 0.0, 9300);
        assert_eq!(toolbar.anchor(), 0.986);
        assert_eq!(toolbar.anchor_release(9400), Some(0.986));
        assert_eq!(toolbar.anchor_release(9500), None, "released once");
        toolbar.pointer(500.0, 500.0, 1000.0, false, 9500);
        toolbar.tick(10100);
        assert_eq!(events.recorded(), [false, true, false]);
    }

    #[test]
    fn the_pill_hangs_centred_on_the_anchor_and_both_stay_inside_the_view() {
        let frame = |width, top, fraction| {
            let frame = pill_anchor_frame(width, top, fraction);
            (frame.left, frame.top, frame.width, frame.height)
        };
        assert_eq!(frame(1000.0, 30.0, 0.5), (486.0, 30.0, 28.0, 14.0));
        assert_eq!(frame(1000.0, 0.0, 0.0), (0.0, 0.0, 28.0, 14.0));
        assert_eq!(frame(1000.0, 0.0, 1.0), (972.0, 0.0, 28.0, 14.0));
        assert_eq!(frame(20.0, 0.0, 0.9), (-4.0, 0.0, 28.0, 14.0));
        // A saved place that is not a fraction is the centre.
        for fraction in [f64::NAN, f64::INFINITY, -0.5, 1.5] {
            assert_eq!(frame(1000.0, 0.0, fraction).0, 486.0, "{fraction}");
        }
        // At the centre the pill stands where it always did.
        assert_eq!(pill_left(1000.0, 300.0, 0.5), 350.0);
        assert_eq!(pill_left(1000.0, 300.0, 0.3), 150.0);
        // Near a side it keeps 8 points from it, and a pill wider than the view is centred.
        assert_eq!(pill_left(1000.0, 300.0, 0.0), 8.0);
        assert_eq!(pill_left(1000.0, 300.0, 1.0), 692.0);
        assert_eq!(pill_left(310.0, 300.0, 0.0), 5.0);
        // Non-finite inputs across FFI must return a finite fallback instead of panicking in clamp.
        for (vw, pw, frac) in [
            (f64::NAN, 300.0, 0.5),
            (1000.0, f64::NAN, 0.5),
            (f64::INFINITY, f64::INFINITY, 0.5),
            (f64::NEG_INFINITY, 300.0, 0.5),
            (1000.0, 300.0, f64::NAN),
            (f64::MAX, -f64::MAX, 0.5),
        ] {
            assert!(
                pill_left(vw, pw, frac).is_finite(),
                "pill_left({vw}, {pw}, {frac})"
            );
        }
        let (toolbar, _) = toolbar();
        for fraction in [f64::NAN, -1.0, 2.0] {
            toolbar.set_anchor(fraction);
            assert_eq!(toolbar.anchor(), 0.5, "{fraction}");
        }
        toolbar.set_anchor(0.25);
        assert_eq!(toolbar.anchor(), 0.25);
        assert_eq!(pill_anchor_label(), "Show toolbar");
    }

    /// One application's window has a tab for the pill and a way out that says what it ends.
    #[test]
    fn one_apps_window_has_words_for_its_tab_and_its_way_out() {
        assert_eq!(pill_tab_label(false), "Show toolbar");
        assert_eq!(pill_tab_label(true), "Hide toolbar");
        assert_eq!(pill_end_stream_label(), "End stream");
    }

    #[test]
    fn invalid_pointer_geometry_never_reveals_the_pill() {
        for (x, y, width) in [
            (f64::NAN, 0.0, 1000.0),
            (500.0, f64::NAN, 1000.0),
            (500.0, 0.0, f64::NAN),
            (f64::INFINITY, 0.0, 1000.0),
            (500.0, f64::INFINITY, 1000.0),
            (500.0, 0.0, f64::INFINITY),
            (-1.0, 0.0, 1000.0),
            (500.0, -1.0, 1000.0),
            (0.0, 0.0, 0.0),
            (0.0, 0.0, -1.0),
        ] {
            let (toolbar, events) = toolbar();
            toolbar.presenting(true, 0);
            toolbar.tick(4000);
            toolbar.pointer(x, y, width, false, 5000);
            toolbar.tick(5080);
            assert_eq!(events.recorded(), [false]);
        }
    }

    #[test]
    fn pins_survive_desktop_clicks_and_only_state_changes_are_reported() {
        let (toolbar, events) = toolbar();
        toolbar.desktop_click(0);
        toolbar.presenting(true, 100);
        toolbar.desktop_click(200);
        toolbar.desktop_click(201);
        assert_eq!(events.recorded(), [false]);
        toolbar.toggle(300);
        toolbar.desktop_click(301);
        toolbar.tick(10000);
        assert_eq!(events.recorded(), [false, true]);
        toolbar.toggle(10100);
        toolbar.desktop_click(10101);
        toolbar.interaction_open(true, 10200);
        toolbar.desktop_click(10201);
        toolbar.tick(20000);
        assert_eq!(events.recorded(), [false, true, false, true]);
        toolbar.interaction_open(false, 20100);
        toolbar.tick(20699);
        assert_eq!(events.recorded(), [false, true, false, true]);
        toolbar.tick(20700);
        toolbar.presenting(false, 20800);
        toolbar.presenting(false, 20801);
        toolbar.desktop_click(20900);
        toolbar.tick(30000);
        assert_eq!(events.recorded(), [false, true, false, true, false, true]);
    }

    #[test]
    fn toolbar_instances_do_not_share_pins_or_deadlines() {
        let (first, first_events) = toolbar();
        let (second, second_events) = toolbar();
        first.presenting(true, 0);
        second.presenting(true, 0);
        first.toggle(100);
        second.tick(4000);
        first.tick(4000);
        assert!(first_events.recorded().is_empty());
        assert_eq!(second_events.recorded(), [false]);
    }

    #[test]
    fn toolbar_callbacks_can_reenter_the_machine() {
        #[derive(Default)]
        struct ReentrantEvents {
            toolbar: Mutex<Option<std::sync::Weak<Toolbar>>>,
            recorded: Mutex<Vec<bool>>,
        }

        impl ToolbarEvents for ReentrantEvents {
            fn on_toolbar(&self, is_shown: bool) {
                self.recorded.lock().unwrap().push(is_shown);
                let toolbar = self.toolbar.lock().unwrap().clone();
                if let Some(toolbar) = toolbar.and_then(|toolbar| toolbar.upgrade()) {
                    toolbar.tick(0);
                }
            }
        }

        let events = Arc::new(ReentrantEvents::default());
        let toolbar = Toolbar::new(events.clone());
        *events.toolbar.lock().unwrap() = Some(Arc::downgrade(&toolbar));
        toolbar.presenting(true, 0);
        toolbar.desktop_click(100);
        assert_eq!(*events.recorded.lock().unwrap(), [false]);
    }

    #[test]
    fn settled_clipboard_and_sound_select_the_ordered_pill_controls() {
        use PillControl::{
            Clipboard, Disconnect, Fullscreen, Keyboard, Microphone, Path, Quality, Sound,
        };
        assert_eq!(
            pill_controls(false, false, None, None, false),
            [Path, Quality, Keyboard, Fullscreen, Disconnect]
        );
        assert_eq!(
            pill_controls(true, false, None, None, false),
            [Path, Quality, Keyboard, Clipboard, Fullscreen, Disconnect]
        );
        assert_eq!(
            pill_controls(false, true, None, None, false),
            [Path, Quality, Keyboard, Sound, Fullscreen, Disconnect]
        );
        assert_eq!(
            pill_controls(true, true, None, None, false),
            [Path, Quality, Keyboard, Clipboard, Sound, Fullscreen, Disconnect]
        );
        assert_eq!(
            pill_controls(true, true, None, None, true),
            [Path, Quality, Keyboard, Clipboard, Sound, Microphone, Fullscreen, Disconnect]
        );
        assert_eq!(
            pill_controls(false, false, None, None, true),
            [Path, Quality, Keyboard, Microphone, Fullscreen, Disconnect]
        );
    }

    /// "Core: pill": the Display control is there only where the host settled `displays` and
    /// lists two or more; with one there is nothing to choose.
    #[test]
    fn the_display_control_is_offered_only_for_a_choice_of_displays() {
        use PillControl::{
            Disconnect, Display, Fullscreen, Keyboard, Microphone, Path, Quality, Sound,
        };
        let list = |availability, count: u8| {
            let display = |id| HostDisplay {
                id,
                is_main: id == 1,
                is_builtin: id == 1,
                is_mirrored: false,
                is_selectable: true,
                pixel_width: 1920,
                pixel_height: 1080,
                scale_percent: 100,
                x: 1920 * i32::from(id - 1),
                y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                rotation_quarters: 0,
            };
            Some(DisplayList {
                availability,
                current: Some(1),
                switching: false,
                displays: (1..=count).map(display).collect(),
            })
        };
        let without = [Path, Quality, Keyboard, Fullscreen, Disconnect];
        let available = DisplayAvailability::Available;
        assert_eq!(
            pill_controls(false, false, list(available, 1), None, false),
            without
        );
        assert_eq!(
            pill_controls(false, false, list(available, 0), None, false),
            without
        );
        let unsupported = DisplayAvailability::HostUnsupported;
        assert_eq!(
            pill_controls(false, false, list(unsupported, 2), None, false),
            without
        );
        let unknown = DisplayAvailability::Unknown;
        assert_eq!(
            pill_controls(false, false, list(unknown, 2), None, false),
            without
        );
        assert_eq!(
            pill_controls(false, false, list(available, 2), None, false),
            [Path, Quality, Keyboard, Display, Fullscreen, Disconnect]
        );
        assert_eq!(
            pill_controls(false, true, list(available, 3), None, true),
            [Path, Quality, Keyboard, Sound, Microphone, Display, Fullscreen, Disconnect]
        );
    }

    /// The headed agent's control leads the pill while an agent drives the window, paused or
    /// not, and is not there otherwise.
    #[test]
    fn the_agent_control_leads_the_pill_only_while_an_agent_drives_the_window() {
        use PillControl::{Agent, Disconnect, Fullscreen, Keyboard, Path, Quality};
        let without = [Path, Quality, Keyboard, Fullscreen, Disconnect];
        assert_eq!(pill_controls(false, false, None, None, false), without);
        for state in [AgentPill::Controlling, AgentPill::Paused] {
            assert_eq!(
                pill_controls(false, false, None, Some(state), false),
                [Agent, Path, Quality, Keyboard, Fullscreen, Disconnect]
            );
        }
    }

    /// Clearing a saved key and joining the host again are two steps, as with
    /// `rdx devices forget-key`: once nothing stands in the way the card offers Try Again in
    /// place of the button, since the next answer that host signs is saved on trust, and where
    /// nothing was cleared it offers the button again.
    #[test]
    fn a_cleared_key_is_followed_by_try_again_and_not_by_a_join() {
        use super::super::HostKeyForgetting;
        use CardAction::{Close, ForgetHostKey, TryAgain};
        let told = String::new();
        let cleared = HostKeyForgetting::Cleared { told: told.clone() };
        assert_eq!(forgetting_card_actions(cleared), [TryAgain, Close]);
        let not_cleared = HostKeyForgetting::NotCleared { told };
        assert_eq!(forgetting_card_actions(not_cleared), [ForgetHostKey, Close]);
    }

    #[test]
    fn every_failure_and_end_has_its_card_sentence_and_spec_actions() {
        use CardAction::{Close, ForgetHostKey, TryAgain};
        let failures = [
            (FailReason::NoPresentation, vec![TryAgain, Close]),
            (FailReason::NotPermitted, vec![Close]),
            (FailReason::Unauthorized, vec![Close]),
            (FailReason::HostKeyMismatch, vec![ForgetHostKey, Close]),
            (FailReason::HostKeysUnreadable, vec![ForgetHostKey, Close]),
            // Clearing a key mends nothing where the keys are not read.
            (FailReason::HostKeysUnprotected, vec![Close]),
            (FailReason::DirectUnavailable, vec![Close]),
            (FailReason::Busy, vec![TryAgain, Close]),
            (FailReason::Unreachable, vec![TryAgain, Close]),
            (FailReason::TailscaleUnavailable, vec![TryAgain, Close]),
            (FailReason::TailscaleNotRunning, vec![TryAgain, Close]),
            (FailReason::Protocol, vec![TryAgain, Close]),
            (FailReason::Internal, vec![TryAgain, Close]),
            (FailReason::NoBinding, vec![TryAgain, Close]),
            (FailReason::UnknownDevice, vec![TryAgain, Close]),
            (FailReason::ThisComputer, vec![TryAgain, Close]),
            (FailReason::NotPaired, vec![TryAgain, Close]),
            (FailReason::PairingStore, vec![TryAgain, Close]),
            (FailReason::PairingNotAccepted, vec![Close]),
            (FailReason::TailscaleNotFound, vec![TryAgain, Close]),
            (FailReason::TailscaleRefused, vec![TryAgain, Close]),
            (FailReason::DeviceNotOwned, vec![Close]),
            (FailReason::DeviceUnclear, vec![TryAgain, Close]),
            (FailReason::AppWindowUnavailable, vec![Close]),
        ];
        for (reason, actions) in failures {
            let state = failed(reason);
            assert_eq!(card_actions(state), actions, "{reason:?}");
            assert!(
                !card_sentence(state, 0, false, None, String::new())
                    .unwrap()
                    .trim()
                    .is_empty(),
                "{reason:?}"
            );
        }
        for reason in (0..=u8::MAX).filter_map(AttemptReason::from_code) {
            let state = failed(FailReason::Attempt(reason));
            assert_eq!(card_actions(state), [TryAgain, Close], "{reason:?}");
            assert!(
                !card_sentence(state, 0, false, None, String::new())
                    .unwrap()
                    .trim()
                    .is_empty(),
                "{reason:?}"
            );
        }
        for (reason, actions) in [
            (EndedReason::HostEnded, vec![TryAgain, Close]),
            (EndedReason::HostStopped, vec![TryAgain, Close]),
            (EndedReason::AccessRemoved, vec![Close]),
            (EndedReason::AccessUnverified, vec![Close]),
            (EndedReason::LanHostingOff, vec![Close]),
            (EndedReason::SignalingLost, vec![TryAgain, Close]),
        ] {
            let state = ended(reason);
            assert_eq!(card_actions(state), actions, "{reason:?}");
            assert!(
                !card_sentence(state, 0, false, None, String::new())
                    .unwrap()
                    .trim()
                    .is_empty(),
                "{reason:?}"
            );
        }
        for (reason, sentence) in [
            (EndedReason::HostStopped, "The host stopped."),
            (EndedReason::HostEnded, "The host ended the session."),
            (
                EndedReason::SignalingLost,
                "The connection to the host was lost.",
            ),
        ] {
            assert_eq!(
                card_sentence(ended(reason), 0, false, None, String::new()).as_deref(),
                Some(sentence),
                "{reason:?}"
            );
        }
        assert_eq!(card_actions(SessionState::Connecting), [CardAction::Cancel]);
        assert!(card_actions(SessionState::Presenting).is_empty());
        assert!(card_actions(ended(EndedReason::Closed)).is_empty());
        assert_eq!(
            card_sentence(SessionState::Presenting, 0, false, None, String::new()),
            None
        );
        assert_eq!(
            card_sentence(ended(EndedReason::Closed), 0, false, None, String::new()),
            None
        );
    }

    #[test]
    fn recovering_shows_the_reason_only_after_two_seconds() {
        assert_eq!(
            card_title(SessionState::Connecting, "<name>".to_owned()),
            Some("Connecting to <name>…".to_owned())
        );
        for reason in (0..=u8::MAX).filter_map(AttemptReason::from_code) {
            let state = SessionState::Recovering { reason };
            assert_eq!(
                card_title(state, String::new()),
                Some("Reconnecting…".to_owned())
            );
            assert!(card_actions(state).is_empty());
            assert_eq!(card_sentence(state, 1999, false, None, String::new()), None);
            assert!(
                !card_sentence(state, 2000, false, None, String::new())
                    .unwrap()
                    .trim()
                    .is_empty(),
                "{reason:?}"
            );
        }
    }

    #[test]
    fn card_words_preserve_reported_reasons_without_guessing_a_host_setting() {
        let reported = "The host ended the session.".to_owned();
        assert_eq!(
            card_sentence(
                ended(EndedReason::HostEnded),
                0,
                false,
                Some(reported.clone()),
                String::new()
            ),
            Some(reported)
        );
        for (state, reported) in [
            (
                ended(EndedReason::AccessRemoved),
                "The pairing with that host was removed.",
            ),
            (
                ended(EndedReason::AccessRemoved),
                "This device is no longer authorized to connect to that host.",
            ),
            (
                failed(FailReason::TailscaleRefused),
                "RDX found a Tailscale on this computer and does not ask it. Its file could be replaced.",
            ),
            (
                SessionState::Connecting,
                "The host did not answer. Trying again.",
            ),
        ] {
            assert_eq!(
                card_sentence(
                    state,
                    0,
                    false,
                    Some(reported.to_owned()),
                    String::new()
                ),
                Some(reported.to_owned())
            );
        }
        let target = failed(FailReason::Attempt(AttemptReason::TargetRefused));
        let safe = Some(
            "The host could not set up the connection for this session. Close the session and \
             connect again."
                .to_owned(),
        );
        assert_eq!(card_sentence(target, 0, false, None, String::new()), safe);
        assert_eq!(
            card_sentence(
                target,
                0,
                false,
                Some("The host could not open its UDP port.".to_owned()),
                String::new()
            ),
            safe
        );
        let state = failed(FailReason::Attempt(AttemptReason::NoHello));
        let inside = card_sentence(state, 0, true, None, String::new()).unwrap();
        assert!(inside.contains("inside Tailscale"));
        assert_ne!(
            Some(inside),
            card_sentence(state, 0, false, None, String::new())
        );
        assert_eq!(
            card_sentence(
                failed(FailReason::NotPermitted),
                0,
                false,
                None,
                String::new()
            ),
            Some("This device is not allowed to connect to that host.".to_owned())
        );
        assert_eq!(
            card_sentence(
                failed(FailReason::DirectUnavailable),
                0,
                false,
                None,
                String::new()
            ),
            Some(no_direct(None))
        );
        assert_eq!(
            card_sentence(
                failed(FailReason::DirectUnavailable),
                0,
                false,
                None,
                "studio.local".to_owned()
            ),
            Some(no_direct(Some("studio.local")))
        );
        for invalid_target in [" ", "'", "--"] {
            assert_eq!(
                card_sentence(
                    failed(FailReason::DirectUnavailable),
                    0,
                    false,
                    Some("That host does not offer Direct sessions.".to_owned()),
                    invalid_target.to_owned()
                ),
                Some(no_direct(None))
            );
        }
    }

    /// What the card says of a host that offers no Direct session: GUI-safe, naming no CLI
    /// command, Cargo feature, or other viewer.
    fn no_direct(target: Option<&str>) -> String {
        match target {
            Some(target) => format!(
                "This host doesn't offer Direct sessions. Update RDX on {target} to the latest \
                 version and make sure it has an H.264 encoder."
            ),
            None => "This host doesn't offer Direct sessions. Update RDX on that computer to the \
                     latest version and make sure it has an H.264 encoder."
                .to_owned(),
        }
    }

    #[test]
    fn input_hints_do_not_call_an_unidentified_view_only_host_this_device() {
        let pill_hint = |input, is_this_device| {
            pill_hint_for(
                input,
                is_this_device,
                ShortcutKeys::Standard,
                KeyboardKind::Windows,
            )
        };
        assert_eq!(
            pill_hint(InputState::Released, false),
            Some("Click or Tab to the desktop to control".to_owned())
        );
        assert_eq!(
            pill_hint(InputState::Controlling, false),
            Some("Controlling · Escape goes remote · Ctrl+Alt+Shift+Escape releases".to_owned())
        );
        assert_eq!(
            pill_hint(InputState::ViewOnly, true),
            Some("View only · This is your device".to_owned())
        );
        assert_eq!(
            pill_hint(InputState::ViewOnly, false),
            Some("View only".to_owned())
        );
        assert_eq!(
            pill_hint(InputState::Paused, false),
            Some("Input paused".to_owned())
        );
    }

    /// While controlling, the hint names the chord that releases under the session's
    /// shortcut keys, with the modifier names of the keyboard the viewer has.
    #[test]
    fn the_controlling_hint_names_the_release_chord_of_the_shortcut_keys() {
        use KeyboardKind::{Apple, Windows};
        for (keys, keyboard, chord) in [
            (ShortcutKeys::Standard, Windows, "Ctrl+Alt+Shift+Escape"),
            (ShortcutKeys::Standard, Apple, "Control+Option+Shift+Escape"),
            (ShortcutKeys::ControlAlt, Windows, "Ctrl+Alt+Escape"),
            (ShortcutKeys::ControlAlt, Apple, "Control+Option+Escape"),
            (ShortcutKeys::ControlShift, Windows, "Ctrl+Shift+Escape"),
            (ShortcutKeys::AltShift, Apple, "Option+Shift+Escape"),
        ] {
            assert_eq!(
                pill_hint_for(InputState::Controlling, false, keys, keyboard),
                Some(format!(
                    "Controlling · Escape goes remote · {chord} releases"
                )),
                "{keys:?} {keyboard:?}"
            );
        }
    }

    #[test]
    fn pill_controls_and_commands_have_spoken_labels_and_switch_states() {
        for (control, label) in [
            (PillControl::Path, "Connection path"),
            (PillControl::Quality, "Quality"),
            (PillControl::Keyboard, "Keyboard"),
            (PillControl::Clipboard, "Clipboard"),
            (PillControl::Sound, "Sound"),
            (PillControl::Disconnect, "Disconnect"),
        ] {
            assert_eq!(pill_label(control, false).as_deref(), Some(label));
            assert_eq!(pill_label(control, true).as_deref(), Some(label));
        }
        assert_eq!(
            pill_label(PillControl::Display, false).as_deref(),
            Some("Display")
        );
        assert_eq!(
            pill_label(PillControl::Display, true).as_deref(),
            Some("Display")
        );
        assert_eq!(
            pill_label(PillControl::Fullscreen, false).as_deref(),
            Some("Fullscreen, off")
        );
        assert_eq!(
            pill_label(PillControl::Fullscreen, true).as_deref(),
            Some("Fullscreen, on")
        );
        assert_eq!(
            pill_label(PillControl::Microphone, false).as_deref(),
            Some("Microphone, off")
        );
        assert_eq!(
            pill_label(PillControl::Microphone, true).as_deref(),
            Some("Microphone, on")
        );
        for (command, label) in [
            (PillCommand::ModifierSwap, "Swap Control and Command"),
            (PillCommand::LocalPointer, "Local pointer"),
            (PillCommand::RemotePointer, "Remote pointer"),
            (
                PillCommand::KeepMediaInsideTailscale,
                "Keep media inside Tailscale",
            ),
            (PillCommand::ShowStatistics, "Show Statistics"),
            (PillCommand::SyncClipboard, "Sync clipboard"),
        ] {
            assert_eq!(pill_command_label(command, false), format!("{label}, off"));
            assert_eq!(pill_command_label(command, true), format!("{label}, on"));
        }
        for (command, label) in [
            (PillCommand::SendKeys, "Send Keys"),
            (PillCommand::CancelClipboard, "Cancel Clipboard"),
            (PillCommand::AllowClipboardAccess, "Allow Clipboard Access"),
        ] {
            assert_eq!(pill_command_label(command, false), label);
            assert_eq!(pill_command_label(command, true), label);
        }
    }

    #[test]
    fn next_tick_ms_reports_exact_deadlines_and_none_when_idle() {
        let (toolbar, events) = toolbar();
        // Pinned while not presenting: no deadline needed.
        assert_eq!(toolbar.next_tick_ms(), None);

        // First presenting peek expires at t + 4000 ms.
        toolbar.presenting(true, 100);
        assert_eq!(toolbar.next_tick_ms(), Some(4100));
        toolbar.tick(4100);
        assert_eq!(events.recorded(), [false]);
        // Hidden with no dwell: idle again.
        assert_eq!(toolbar.next_tick_ms(), None);

        // Dwelling in the top band (outside the anchor and pill) schedules reveal at t + 80 ms.
        toolbar.pointer(320.0, 1.0, 1000.0, false, 5000);
        assert_eq!(toolbar.next_tick_ms(), Some(5080));
        toolbar.tick(5080);
        assert_eq!(events.recorded(), [false, true]);
        // Shown and not near pill: away timer hides at t + 600 ms.
        assert_eq!(toolbar.next_tick_ms(), Some(5680));

        // Moving onto the pill cancels the away timer (no polling while hovering).
        toolbar.pointer(500.0, 30.0, 1000.0, false, 5200);
        assert_eq!(toolbar.next_tick_ms(), None);

        // Moving away restarts the 600 ms hide deadline.
        toolbar.pointer(500.0, 300.0, 1000.0, false, 6000);
        assert_eq!(toolbar.next_tick_ms(), Some(6600));
        toolbar.tick(6600);
        assert_eq!(events.recorded(), [false, true, false]);
        assert_eq!(toolbar.next_tick_ms(), None);
    }

    #[test]
    fn top_edge_reveal_follows_dragged_anchor() {
        let (toolbar, events) = toolbar();
        toolbar.set_anchor(0.9);
        toolbar.presenting(true, 100);
        toolbar.tick(4100);
        assert_eq!(events.recorded(), [false]);

        // Dwelling at the old center (x=500, >200pt from clamped anchor ~900) does not reveal.
        toolbar.pointer(500.0, 1.0, 1000.0, false, 5000);
        toolbar.tick(5200);
        assert_eq!(events.recorded(), [false]);

        // Dwelling at the top edge near the dragged anchor reveals after 80 ms.
        toolbar.pointer(880.0, 1.0, 1000.0, false, 5300);
        toolbar.tick(5380);
        assert_eq!(events.recorded(), [false, true]);
    }
}
