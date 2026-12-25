//! Switching between a host's displays (the display-switch design, section 5, "Shared"): what a
//! platform supplies to the switch machine. Both hosts compile it; nothing in it is of one
//! platform. A macOS host implements [`DisplayPlatform`] over ScreenCaptureKit and its main
//! thread, a Windows host over DXGI duplication and its pump.
//!
//! Every method answers at once and takes brief locks only: the machine runs on the session's
//! loop, which never waits for capture or input. What takes time (re-pointing capture, the first
//! sample of the new display) the machine asks for and then polls.

use rdx_input::displays::{
    self, Entry, PictureReason, Ready, Select, SelectResult, Spacing, State, MAX_ENTRIES,
    SEND_INTERVAL, SWITCH_INTERVAL,
};
use std::{fmt, time::Duration};

/// The system's key for a display: on a Mac the display's UUID, on Windows the adapter's LUID
/// with the output's device name. It is kept in memory only: never sent, saved or logged, so
/// its `Debug` shows nothing of it.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct DisplayKey(Box<[u8]>);

impl DisplayKey {
    pub fn new(bytes: &[u8]) -> Self {
        Self(bytes.into())
    }

    /// The key's bytes, for the platform that finds the display by them; never to be sent, saved
    /// or logged.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for DisplayKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("DisplayKey(..)")
    }
}

/// One display the host can capture and show by itself, as the platform reads it now: an
/// active display that is not the mirror of another (the design's section 3). Numbers only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlatformDisplay {
    pub key: DisplayKey,
    /// The host's main display now (on Windows, the primary monitor).
    pub is_main: bool,
    /// The computer's own panel.
    pub is_built_in: bool,
    /// Other displays show this one's picture.
    pub is_mirrored: bool,
    /// The host would switch to it; a Windows host lists an output it cannot capture as not
    /// selectable.
    pub is_selectable: bool,
    /// Native backing pixels in the current rotation.
    pub pixel_width: u16,
    pub pixel_height: u16,
    /// Backing pixels per point, in hundredths; 0 when unknown.
    pub scale_percent: u16,
    /// The display's rectangle in the host's arrangement, in points, the main display's
    /// top-left at 0, 0.
    pub x: i32,
    pub y: i32,
    pub width: u16,
    pub height: u16,
    /// Hz, 0 when unknown.
    pub refresh_hz: u16,
    /// Quarter turns, 0 to 3.
    pub rotation: u8,
}

/// A new reading of the host's displays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Displays {
    /// In the system's own order (a Mac's display number; on Windows the order `EnumOutputs`
    /// gives). The machine orders them for the wire.
    pub displays: Vec<PlatformDisplay>,
    /// The display capture shows now, when the platform knows it. At a session's start this
    /// is the display the first picture is of.
    pub capturing: Option<DisplayKey>,
}

/// How the newest [`DisplayPlatform::repoint`] stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repoint {
    /// Capture is being re-pointed; no sample of the display has reached the feed yet.
    Pending,
    /// The first complete sample of the display reached the closed feed, capture's geometry is
    /// the display's with a new revision, the sampling rate and the fit follow it, and the input
    /// sink points at that geometry. Nothing of it has been encoded: the feed is still closed.
    Shown,
    /// Capture could not be pointed at the display, by either way the platform has.
    Failed,
}

/// What the host now shows, for what the host says of itself: the Mac development host's
/// window ("Capturing display 2 of 3") and the `lifecycle` log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Showing {
    /// The picture's generation, which rises at every re-point.
    pub picture_gen: u16,
    pub reason: PictureReason,
    /// The display's place in the list, 1 being the first; None when there is none to show.
    pub position: Option<u8>,
    /// How many displays the host lists.
    pub count: u8,
}

impl Showing {
    /// The `lifecycle` log line: numbers and a fixed word only.
    pub fn lifecycle_line(&self) -> String {
        format!(
            "session display gen={} reason={} displays={}",
            self.picture_gen,
            reason_word(self.reason),
            self.count
        )
    }
}

/// The fixed word of a picture's reason.
pub fn reason_word(reason: PictureReason) -> &'static str {
    match reason {
        PictureReason::SessionStart => "start",
        PictureReason::Requested => "requested",
        PictureReason::DisplayRemoved => "removed",
        PictureReason::GeometryChanged => "geometry",
        PictureReason::CaptureFailed => "capture_failed",
        PictureReason::Other(_) => "other",
    }
}

/// What a platform supplies to the switch machine: the list, the re-point, the feed to the
/// encoder and the input lease (the design's section 5). One switch runs at a time, in this
/// order: [`Self::close_feed`], the layout generation, [`Self::end_lease`], [`Self::repoint`],
/// [`Self::repoint_state`] polled until [`Repoint::Shown`], [`Self::open_feed`]. Every method
/// answers at once.
pub trait DisplayPlatform {
    /// The displays as the platform read them since the last call, None when it read nothing
    /// new. The first reading comes once capture runs. A platform reads again when the system
    /// reports a reconfiguration, and as a floor when its per-read geometry check fails.
    fn take_displays(&self) -> Option<Displays>;

    /// Whether the desktop can be captured now: false on a Windows lock screen or secure
    /// desktop, where a select is answered "capture failed" and nothing switches, also for a
    /// list that changed, until capture runs again.
    fn can_capture(&self) -> bool;

    /// Closes the encoder's feed: no capture sample, refresh or heartbeat of the display shown
    /// is encoded once this returns, a frame in flight has finished or was dropped, and nothing
    /// of it can still be submitted. Capture goes on handing samples to the closed feed, which
    /// keeps only the newest.
    fn close_feed(&self);

    /// Ends the input lease as an attempt's end does: every held key and button is released on
    /// the display shown, a new epoch starts and what was stamped under the old one is ignored.
    /// The input is marked as rebinding, so a geometry that is absent or of another revision
    /// does not end the session until the switch is done.
    fn end_lease(&self);

    /// Points capture at `display`; a later call replaces an earlier one. The platform fits the
    /// display into the viewer's box, takes its sampling rate and recomputes its geometry.
    fn repoint(&self, display: &DisplayKey);

    /// How the newest [`Self::repoint`] stands.
    fn repoint_state(&self) -> Repoint;

    /// Opens the feed: the newest sample, of the display now shown, is encoded as a key frame,
    /// and capture feeds the encoder again.
    fn open_feed(&self);

    /// What the host now shows, at each new picture.
    fn showing(&self, showing: Showing);
}

/// How long a switch may go without a sample of its display before the host returns to the
/// display it left, or the main display (the design's section 5, "Bounds").
pub const SAMPLE_WAIT: Duration = Duration::from_millis(1500);

/// How long a session goes on with no display to show before it ends.
pub const NO_DISPLAY_WAIT: Duration = Duration::from_secs(30);

/// The stage a session ends with when it had no display to show for [`NO_DISPLAY_WAIT`].
pub const NO_DISPLAY: &str = "no_display";

/// The session's display totals, for the Direct totals line: `dm_display_switches`,
/// `dm_display_fallbacks` and `dm_picture_gen`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayTotals {
    /// Re-points the host began, whatever began them.
    pub switches: u64,
    /// Of those, the ones the host made because a display went away or could not be shown.
    pub fallbacks: u64,
    /// The newest picture generation.
    pub picture_gen: u16,
}

/// A display of the list, with the session's id for it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Listed {
    id: u8,
    display: PlatformDisplay,
}

/// A switch to begin: where to, why, the answer it gives a select, and what the run of
/// switches it belongs to tried before.
struct Plan {
    target: DisplayKey,
    reason: PictureReason,
    answer: Option<SelectResult>,
    tried: Vec<DisplayKey>,
}

impl Plan {
    /// A switch the host makes by itself, the first of its run.
    fn host(target: DisplayKey, reason: PictureReason) -> Self {
        Self {
            target,
            reason,
            answer: None,
            tried: Vec::new(),
        }
    }
}

/// The switch in progress.
struct Switch {
    target: DisplayKey,
    /// The display it left, when there was one.
    from: Option<DisplayKey>,
    reason: PictureReason,
    /// The answer it gives the select it acts on; None for a switch the host made.
    answer: Option<SelectResult>,
    /// Every display this run of switches tried, so a return never tries one twice.
    tried: Vec<DisplayKey>,
    /// When it returns to another display unless a sample came.
    deadline: Duration,
}

/// The switch machine of one session that settled `displays` (the design's section 5,
/// "Shared"): the id table, the 500 ms spacing with the newest request winning, the bounds, and
/// the DISPLAY_STATE built from what the platform reports. The session's loop owns it, feeds it
/// the viewer's DISPLAY_SELECT and DISPLAY_READY, turns it with the platform, sends the state it
/// gives and holds input grants while [`Self::is_input_held`].
pub struct DisplaySwitch {
    /// The session's id of every display it listed: never reused, kept in memory only.
    ids: Vec<(DisplayKey, u8)>,
    /// The next id to give; above 255 no display is given one any more.
    next_id: u16,
    /// The newest list, in the wire's order.
    listed: Vec<Listed>,
    /// The first list arrived, and with it the first picture.
    has_started: bool,
    list_rev: u16,
    picture_gen: u16,
    layout_gen: u16,
    select_serial: u16,
    select_result: SelectResult,
    reason: PictureReason,
    /// The display the picture is of; None when there is none to show.
    current: Option<DisplayKey>,
    switch: Option<Switch>,
    selects: Spacing<Select>,
    /// Input waits for DISPLAY_READY of the newest picture.
    is_held: bool,
    /// A state the viewer has not been sent, and when the last one went: states go at most
    /// once every SEND_INTERVAL.
    is_state_owed: bool,
    state_sent_at: Option<Duration>,
    /// The picture the last state sent named: a DISPLAY_READY can only answer that one.
    sent_gen: Option<u16>,
    /// Since when there has been no display to show.
    no_display_since: Option<Duration>,
    /// The newest list read while the desktop could not be captured, taken once it can.
    held_list: Option<Displays>,
    /// Since when the desktop could not be captured: no switch begins and no bound runs.
    uncaptured_since: Option<Duration>,
    totals: DisplayTotals,
}

impl Default for DisplaySwitch {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplaySwitch {
    pub fn new() -> Self {
        Self {
            ids: Vec::new(),
            next_id: 1,
            listed: Vec::new(),
            has_started: false,
            list_rev: 1,
            picture_gen: 0,
            layout_gen: 0,
            select_serial: 0,
            select_result: SelectResult::Applied,
            reason: PictureReason::SessionStart,
            current: None,
            switch: None,
            selects: Spacing::new(SWITCH_INTERVAL),
            is_held: false,
            is_state_owed: false,
            state_sent_at: None,
            sent_gen: None,
            no_display_since: None,
            held_list: None,
            uncaptured_since: None,
            totals: DisplayTotals::default(),
        }
    }

    /// The viewer's newest DISPLAY_SELECT: it replaces one that waits, and is acted on at the
    /// next turn the spacing allows.
    pub fn select(&mut self, select: Select) {
        self.selects.offer(select);
    }

    /// The viewer shows the picture `ready` names: input resumes when that is the newest one,
    /// the viewer was sent a state of it and it is of a display. A state owed for a new list of
    /// the same picture does not hold it. Any other is ignored.
    pub fn ready(&mut self, ready: Ready) {
        let is_newest = ready.picture_gen == self.picture_gen;
        let was_sent = self.sent_gen == Some(self.picture_gen);
        if is_newest && was_sent && self.switch.is_none() && self.current.is_some() {
            self.is_held = false;
        }
    }

    /// Whether input grants wait for DISPLAY_READY: from a switch's start until the viewer
    /// shows its picture.
    pub fn is_input_held(&self) -> bool {
        self.is_held
    }

    /// Whether a switch is in progress: the platform is polled for its first sample.
    pub fn is_switching(&self) -> bool {
        self.switch.is_some()
    }

    pub fn totals(&self) -> DisplayTotals {
        DisplayTotals {
            picture_gen: self.picture_gen,
            ..self.totals
        }
    }

    /// One turn at `now`: a new list, the switch in progress, the newest select. `begin_layout`
    /// gives the layout generation the next frame carries. An error ends the session: there
    /// was no display to show for [`NO_DISPLAY_WAIT`].
    ///
    /// While the desktop cannot be captured (a Windows lock screen or secure desktop, the
    /// design's section 5 and `docs/direct.md` §21.3) the host begins no switch it could not
    /// show: a new list waits, a switch that failed returns only once capture runs, and neither
    /// its bound nor the wait for a display runs meanwhile. The first list is taken at once,
    /// which begins no switch.
    pub fn turn(
        &mut self,
        now: Duration,
        platform: &dyn DisplayPlatform,
        begin_layout: &mut dyn FnMut() -> u16,
    ) -> Result<(), &'static str> {
        self.follow_capture(platform.can_capture(), now);
        if let Some(displays) = platform.take_displays() {
            self.held_list = Some(displays);
        }
        if self.uncaptured_since.is_none() || !self.has_started {
            if let Some(displays) = self.held_list.take() {
                self.apply_list(displays, now, platform, begin_layout);
            }
        }
        if self.switch.is_some() {
            self.follow_switch(now, platform, begin_layout);
        }
        if self.has_started && self.switch.is_none() {
            if let Some(select) = self.selects.take(now) {
                self.act_on(select, now, platform, begin_layout);
            }
        }
        match self
            .no_display_since
            .filter(|_| self.uncaptured_since.is_none())
        {
            Some(since) if self.current.is_none() && now >= since + NO_DISPLAY_WAIT => {
                Err(NO_DISPLAY)
            }
            _ => Ok(()),
        }
    }

    /// Notes whether the desktop can be captured at `now`. Once it can again, the switch's
    /// bound and the wait for a display are put off by the time it could not.
    fn follow_capture(&mut self, can_capture: bool, now: Duration) {
        match (can_capture, self.uncaptured_since) {
            (false, None) => self.uncaptured_since = Some(now),
            (true, Some(since)) => {
                self.uncaptured_since = None;
                let paused = now.saturating_sub(since);
                if let Some(no_display_since) = &mut self.no_display_since {
                    *no_display_since += paused;
                }
                if let Some(switch) = &mut self.switch {
                    switch.deadline += paused;
                }
            }
            _ => {}
        }
    }

    /// The state to send at `now`, when one is owed, no switch is in progress and the spacing
    /// allows it. It stays owed until [`Self::state_sent`].
    pub fn state_due(&self, now: Duration) -> Option<Vec<u8>> {
        if !self.is_state_owed || self.switch.is_some() {
            return None;
        }
        if now < self.state_may_go() {
            return None;
        }
        // The list is cut to MAX_ENTRIES, so the state always encodes; one that did not would
        // stay owed and keep input held, which is the safe side.
        displays::encode_state(&self.state()).ok()
    }

    /// The state [`Self::state_due`] gave went out at `now`.
    pub fn state_sent(&mut self, now: Duration) {
        self.state_sent_at = Some(now);
        self.sent_gen = Some(self.picture_gen);
        self.is_state_owed = false;
    }

    /// When the next state may go.
    fn state_may_go(&self) -> Duration {
        self.state_sent_at
            .map_or(Duration::ZERO, |at| at + SEND_INTERVAL)
    }

    /// How soon the machine wants its next turn after `now`: a select or a state the spacing
    /// holds, a switch's bound, or the end of a session without a display. A switch in progress
    /// is also polled by the loop's own short wait.
    pub fn next_due(&self, now: Duration) -> Option<Duration> {
        let select = self.selects.due_at().filter(|_| self.switch.is_none());
        let is_state_due = self.is_state_owed && self.switch.is_none();
        let state = is_state_due.then(|| self.state_may_go().max(now));
        // Neither bound runs while the desktop cannot be captured.
        let is_paused = self.uncaptured_since.is_some();
        let switch = self
            .switch
            .as_ref()
            .filter(|_| !is_paused)
            .map(|switch| switch.deadline);
        let no_display = self
            .no_display_since
            .filter(|_| self.current.is_none() && !is_paused)
            .map(|since| since + NO_DISPLAY_WAIT);
        [select, state, switch, no_display]
            .into_iter()
            .flatten()
            .min()
            .map(|at| at.saturating_sub(now))
    }

    fn state(&self) -> State {
        State {
            is_input_held: self.is_held,
            has_more_displays: self.listed.len() > MAX_ENTRIES,
            list_rev: self.list_rev,
            picture_gen: self.picture_gen,
            layout_gen: self.layout_gen,
            select_serial: self.select_serial,
            select_result: self.select_result,
            reason: self.reason,
            current_display: self
                .current
                .as_ref()
                .and_then(|key| self.id_listed(key))
                .unwrap_or(0),
            displays: self.entries(),
        }
    }

    fn entries(&self) -> Vec<Entry> {
        self.listed
            .iter()
            .take(MAX_ENTRIES)
            .map(|listed| entry(listed.id, &listed.display))
            .collect()
    }

    /// The displays the viewer was told of in the newest list that the session may select, with
    /// the session's id of each, in the wire's order: what a still of every display shows.
    pub fn selectable(&self) -> Vec<(u8, DisplayKey)> {
        self.listed
            .iter()
            .take(MAX_ENTRIES)
            .filter(|listed| listed.display.is_selectable)
            .map(|listed| (listed.id, listed.display.key.clone()))
            .collect()
    }

    /// The key of the display `id` names among [`Self::selectable`]; None for an id the viewer
    /// was not told of in the newest list, or for one the session may not select.
    pub fn selectable_key(&self, id: u8) -> Option<DisplayKey> {
        self.selectable()
            .into_iter()
            .find(|(listed, _)| *listed == id)
            .map(|(_, key)| key)
    }

    /// The id of a display the list holds now.
    fn id_listed(&self, key: &DisplayKey) -> Option<u8> {
        self.find(key).map(|listed| listed.id)
    }

    fn find(&self, key: &DisplayKey) -> Option<&Listed> {
        self.listed.iter().find(|listed| listed.display.key == *key)
    }

    /// The display to fall back to: the main display when it can be shown, else the first that
    /// can, of those not in `tried`.
    fn fallback(&self, tried: &[DisplayKey]) -> Option<DisplayKey> {
        let untried =
            |listed: &&Listed| listed.display.is_selectable && !tried.contains(&listed.display.key);
        let main = self
            .listed
            .iter()
            .filter(untried)
            .find(|listed| listed.display.is_main);
        main.or_else(|| self.listed.iter().find(untried))
            .map(|listed| listed.display.key.clone())
    }

    /// The id of `key`, given at its first listing; None once 255 were given.
    fn id_of(&mut self, key: &DisplayKey) -> Option<u8> {
        if let Some((_, id)) = self.ids.iter().find(|(known, _)| known == key) {
            return Some(*id);
        }
        let id = u8::try_from(self.next_id).ok()?;
        self.next_id += 1;
        self.ids.push((key.clone(), id));
        Some(id)
    }

    /// Takes a new list: ids for new displays, the wire's order, and what the change means for
    /// the display shown (the design's section 5, "A display that changes under the session").
    fn apply_list(
        &mut self,
        displays: Displays,
        now: Duration,
        platform: &dyn DisplayPlatform,
        begin_layout: &mut dyn FnMut() -> u16,
    ) {
        let previous = std::mem::take(&mut self.listed);
        self.listed = self.order(displays.displays);
        if previous.is_empty() || self.listed != previous {
            if self.has_started {
                self.list_rev = self.list_rev.wrapping_add(1);
            }
            self.is_state_owed = true;
        }
        if !self.has_started {
            self.start(displays.capturing, now, platform);
            return;
        }
        if self.switch.is_some() {
            return;
        }
        match &self.current {
            Some(current) => match (
                self.find(current),
                previous.iter().find(|l| l.display.key == *current),
            ) {
                (None, _) => {
                    self.fall_back(PictureReason::DisplayRemoved, now, platform, begin_layout)
                }
                (Some(now_listed), Some(before))
                    if is_moved(&before.display, &now_listed.display) =>
                {
                    let key = current.clone();
                    self.begin(
                        Plan::host(key, PictureReason::GeometryChanged),
                        now,
                        platform,
                        begin_layout,
                    );
                }
                _ => {}
            },
            None => self.fall_back(PictureReason::DisplayRemoved, now, platform, begin_layout),
        }
    }

    /// The wire's order (the design's section 3): the main display first, then by x, then y,
    /// then the system's order. Duplicate keys are deduplicated so `encode_state` never fails
    /// with `Malformed`. Displays past the 255th id are left out.
    fn order(&mut self, displays: Vec<PlatformDisplay>) -> Vec<Listed> {
        let mut ordered: Vec<_> = displays.into_iter().enumerate().collect();
        ordered.sort_by_key(|(system, display)| (!display.is_main, display.x, display.y, *system));
        let mut seen = Vec::with_capacity(ordered.len());
        ordered
            .into_iter()
            .filter_map(|(_, display)| {
                if seen.contains(&display.key) {
                    return None;
                }
                let id = self.id_of(&display.key)?;
                seen.push(display.key.clone());
                Some(Listed { id, display })
            })
            .collect()
    }

    /// The first picture: of the display capture shows, or the main one.
    fn start(
        &mut self,
        capturing: Option<DisplayKey>,
        now: Duration,
        platform: &dyn DisplayPlatform,
    ) {
        self.has_started = true;
        self.picture_gen = 1;
        self.reason = PictureReason::SessionStart;
        self.current = capturing
            .filter(|key| self.find(key).is_some())
            .or_else(|| self.fallback(&[]));
        if self.current.is_none() {
            self.no_display_since = Some(now);
        }
        self.is_state_owed = true;
        self.say_showing(platform);
    }

    /// Acts on the newest select (the design's section 4, "Whole state, latest wins").
    fn act_on(
        &mut self,
        select: Select,
        now: Duration,
        platform: &dyn DisplayPlatform,
        begin_layout: &mut dyn FnMut() -> u16,
    ) {
        self.select_serial = select.serial;
        self.is_state_owed = true;
        let target = self
            .listed
            .iter()
            .find(|listed| listed.id == select.display && listed.display.is_selectable)
            .map(|listed| listed.display.key.clone());
        let Some(target) = target else {
            self.select_result = SelectResult::NoSuchDisplay;
            return;
        };
        if self.current.as_ref() == Some(&target) {
            self.select_result = SelectResult::Applied;
            return;
        }
        if !platform.can_capture() {
            self.select_result = SelectResult::CaptureFailed;
            return;
        }
        let plan = Plan {
            answer: Some(SelectResult::Applied),
            ..Plan::host(target, PictureReason::Requested)
        };
        self.begin(plan, now, platform, begin_layout);
    }

    /// Falls back to the main display, or to none, for `reason`.
    fn fall_back(
        &mut self,
        reason: PictureReason,
        now: Duration,
        platform: &dyn DisplayPlatform,
        begin_layout: &mut dyn FnMut() -> u16,
    ) {
        match self.fallback(&[]) {
            Some(target) => self.begin(Plan::host(target, reason), now, platform, begin_layout),
            None => self.show_nothing(reason, platform, begin_layout, now),
        }
    }

    /// Begins a switch to `target` (the design's section 5, steps 1 to 4): the feed closes,
    /// the next frame gets a new layout generation and the picture a new generation, the lease
    /// ends, and capture is re-pointed.
    fn begin(
        &mut self,
        plan: Plan,
        now: Duration,
        platform: &dyn DisplayPlatform,
        begin_layout: &mut dyn FnMut() -> u16,
    ) {
        let Plan {
            target,
            reason,
            answer,
            mut tried,
        } = plan;
        platform.close_feed();
        self.layout_gen = begin_layout();
        self.next_picture();
        platform.end_lease();
        self.is_held = true;
        platform.repoint(&target);
        self.totals.switches += 1;
        if matches!(
            reason,
            PictureReason::DisplayRemoved | PictureReason::CaptureFailed
        ) {
            self.totals.fallbacks += 1;
        }
        tried.push(target.clone());
        self.switch = Some(Switch {
            target,
            from: self.current.clone(),
            reason,
            answer,
            tried,
            deadline: now + SAMPLE_WAIT,
        });
    }

    fn next_picture(&mut self) {
        self.picture_gen = match self.picture_gen.wrapping_add(1) {
            0 => 1,
            next => next,
        };
    }

    /// Follows the switch in progress: done at the display's first sample (steps 5 and 6),
    /// otherwise back to the display it left or the main one once it failed, its display went
    /// away or its bound passed.
    fn follow_switch(
        &mut self,
        now: Duration,
        platform: &dyn DisplayPlatform,
        begin_layout: &mut dyn FnMut() -> u16,
    ) {
        let Some(switch) = &self.switch else {
            return;
        };
        let is_listed = self.find(&switch.target).is_some();
        let state = platform.repoint_state();
        if is_listed && state == Repoint::Shown {
            self.finish(platform);
            return;
        }
        if is_listed && state == Repoint::Pending && now < switch.deadline {
            return;
        }
        if self.uncaptured_since.is_some() {
            return;
        }
        let Some(failed) = self.switch.take() else {
            return;
        };
        let reason = if is_listed {
            PictureReason::CaptureFailed
        } else {
            PictureReason::DisplayRemoved
        };
        // A select the switch acted on is answered "capture failed"; one whose display went
        // away while it ran is answered as it would have been after the removal.
        let answer = failed.answer.map(|_| match reason {
            PictureReason::DisplayRemoved => SelectResult::NoSuchDisplay,
            _ => SelectResult::CaptureFailed,
        });
        let back = failed
            .from
            .filter(|from| self.find(from).is_some() && !failed.tried.contains(from))
            .or_else(|| self.fallback(&failed.tried));
        if let Some(answer) = answer {
            self.select_result = answer;
        }
        match back {
            Some(back) => {
                let plan = Plan {
                    tried: failed.tried,
                    ..Plan::host(back, reason)
                };
                self.begin(plan, now, platform, begin_layout);
            }
            None => self.show_nothing(reason, platform, begin_layout, now),
        }
    }

    /// The display's first sample came: input points at it already, so the feed opens and the
    /// state that holds input until DISPLAY_READY is owed.
    fn finish(&mut self, platform: &dyn DisplayPlatform) {
        let Some(switch) = self.switch.take() else {
            return;
        };
        platform.open_feed();
        self.current = Some(switch.target);
        self.reason = switch.reason;
        if let Some(answer) = switch.answer {
            self.select_result = answer;
        }
        self.no_display_since = None;
        self.is_state_owed = true;
        self.say_showing(platform);
    }

    /// No display can be shown: the picture's generation rises with no display, input stays
    /// held and the feed opens again, so the last picture stays; the session ends after
    /// [`NO_DISPLAY_WAIT`] unless a display returns.
    fn show_nothing(
        &mut self,
        reason: PictureReason,
        platform: &dyn DisplayPlatform,
        begin_layout: &mut dyn FnMut() -> u16,
        now: Duration,
    ) {
        if self.current.is_some() || self.no_display_since.is_none() {
            platform.close_feed();
            self.layout_gen = begin_layout();
            self.next_picture();
            platform.end_lease();
            self.no_display_since = Some(now);
        }
        self.current = None;
        self.reason = reason;
        self.is_held = true;
        platform.open_feed();
        self.is_state_owed = true;
        self.say_showing(platform);
    }

    fn say_showing(&self, platform: &dyn DisplayPlatform) {
        let position = self.current.as_ref().and_then(|key| {
            let place = self
                .listed
                .iter()
                .position(|listed| listed.display.key == *key)?;
            u8::try_from(place + 1).ok()
        });
        platform.showing(Showing {
            picture_gen: self.picture_gen,
            reason: self.reason,
            position,
            count: u8::try_from(self.listed.len()).unwrap_or(u8::MAX),
        });
    }
}

/// Whether the shown display's geometry changed: its resolution, rotation, scale or place in
/// the arrangement, or its refresh rate, which the sampling rate follows.
fn is_moved(before: &PlatformDisplay, after: &PlatformDisplay) -> bool {
    let geometry = |display: &PlatformDisplay| {
        (
            display.pixel_width,
            display.pixel_height,
            display.scale_percent,
            display.x,
            display.y,
            display.width,
            display.height,
            display.rotation,
            display.refresh_hz,
        )
    };
    geometry(before) != geometry(after)
}

fn entry(id: u8, display: &PlatformDisplay) -> Entry {
    Entry {
        id,
        is_main: display.is_main,
        is_built_in: display.is_built_in,
        is_mirrored: display.is_mirrored,
        is_selectable: display.is_selectable,
        pixel_width: display.pixel_width,
        pixel_height: display.pixel_height,
        scale_percent: display.scale_percent,
        x: display.x,
        y: display.y,
        width: display.width,
        height: display.height,
        refresh_hz: display.refresh_hz,
        rotation: display.rotation.min(displays::MAX_ROTATION),
    }
}

#[cfg(test)]
mod tests;
