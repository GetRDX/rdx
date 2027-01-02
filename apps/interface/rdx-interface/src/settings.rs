//! The Settings page of the home window, top to bottom: Appearance, whose choices (theme, code
//! font, text size) are radio groups that take effect at once in every window through
//! [`crate::appearance::choose`]; the viewer's settings in the shared sheet's groups (Controls
//! and display, Connection, Sessions, Clipboard and privacy, Quality), which the interface edits
//! for the viewer it starts ([`crate::viewer_settings`]); in Quality also Reset Quality for
//! Every Device, asked twice before it acts ([`reset_all`]), the update check's switch, an
//! interface preference, and Check for Updates… ([`crate::updates`]); then Hosting: the host's
//! line, and Restart Hosting, asked twice ([`hosting`]).
//!
//! What Appearance shows is [`model::model`], what the viewer's groups show [`viewer::Shown`],
//! and what the two sections asked twice show [`armed::Section`]; the drawing is in `paint` and
//! `viewer_paint`. A control that takes focus is scrolled into view, by the places the page's
//! controls had when last prepainted.
//!
//! Restart Hosting disconnects whoever is connected and Reset All forgets every device's
//! quality, so the page sends the hub only what a press of one of their buttons names
//! ([`armed::Section`] never names `Act::RestartHosting` or `Act::ResetAllQuality`), and
//! nothing as it is shown, drawn, hovered or focused. The hub lets one arm stand at a time.
//! Whatever else could move the page under a pointer that did not move takes a standing arm
//! away first ([`SettingsPage::disarm`]): any other control of the page, the look changing, and
//! the viewer's settings changing by themselves (a read, the codecs' answer, a save's answer).
//! Which page is on screen is the router's ([`crate::home::Home::show_page`]), and the hub takes
//! the arm away as any other page is shown.

pub mod armed;
pub mod model;
mod paint;
pub mod reset_all;
pub mod viewer;
mod viewer_paint;

use crate::appearance::{self, Appearance, Choice};
use crate::faults::Faults;
use crate::frame;
use crate::hub::HubRunner;
use crate::layout;
use crate::live::{self, HeldWords, Keyboard, Moment, Speak};
use crate::reveal::{Span, shift_to_show};
use crate::updates::runner::UpdateRunner;
use crate::viewer_settings::ViewerSettingsEditor;
use armed::{Cause, Control, Section, Target, Twice, focus_after};
use gpui::{
    AppContext, Bounds, Context, Entity, FocusHandle, IntoElement, Pixels, Render, ScrollHandle,
    Subscription, Window, point, px,
};
use model::{Failures, Model, model};
use rdx_app::prefs::{Mono, TextSize, Theme};
use rdx_app_chrome::hub::{Act, Page};
use rdx_app_chrome::settings_sheet::SettingId;
use rdx_words::interface;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use viewer::{Key, Press, Shown};

/// The options of the theme group, in the order they are listed, with their words.
const THEMES: [(Theme, &str); 3] = [
    (Theme::System, interface::THEME_SYSTEM),
    (Theme::Light, interface::THEME_LIGHT),
    (Theme::Dark, interface::THEME_DARK),
];

/// The options of the code font group.
const MONOS: [(Mono, &str); 2] = [
    (Mono::Bundled, interface::MONO_BUNDLED),
    (Mono::System, interface::MONO_SYSTEM),
];

/// One of the Appearance section's choice groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Group {
    Theme,
    Mono,
    TextSize,
}

impl Group {
    /// How many options the group has.
    fn len(self) -> usize {
        match self {
            Self::Theme => THEMES.len(),
            Self::Mono => MONOS.len(),
            Self::TextSize => TextSize::STEPS.len(),
        }
    }

    /// The group's element id.
    fn id(self) -> &'static str {
        match self {
            Self::Theme => "theme",
            Self::Mono => "mono",
            Self::TextSize => "text-size",
        }
    }
}

/// An option of a group: the group and the option's place in it.
type Slot = (Group, usize);

/// Where a control of the page was last prepainted, for scrolling it into view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Spot {
    Appearance(Slot),
    Viewer(Key),
    ViewerMenu(SettingId),
    /// The update check's switch.
    Updates,
    /// Check for Updates….
    CheckNow,
    /// The heading of Quality (for Reset All).
    Heading(Twice),
    /// A section's row of buttons, or the confirmation card in its place.
    Controls(Twice),
}

/// What a section asked twice keeps for the page's life: its buttons' focus handles (tab
/// stops), its heading's (taken from code only), and how its live words reach a screen reader.
struct AskedTwice {
    focus: HashMap<Control, FocusHandle>,
    heading: FocusHandle,
    line_words: HeldWords,
    announcement_words: HeldWords,
    /// The announcement of the arm that stands, made as it began, so that its countdown does
    /// not make it new every second.
    announcement: Option<String>,
}

impl AskedTwice {
    fn new(heading: FocusHandle, cx: &mut Context<SettingsPage>) -> Self {
        let focus = [
            Control::Arm,
            Control::Retry,
            Control::Cancel,
            Control::Confirm,
        ]
        .into_iter()
        .map(|control| (control, cx.focus_handle().tab_stop(true)))
        .collect();
        Self {
            focus,
            heading,
            line_words: HeldWords::default(),
            announcement_words: HeldWords::default(),
            announcement: None,
        }
    }

    /// The section's control that holds the keyboard, if one does.
    fn focused(&self, window: &Window) -> Option<Control> {
        self.focus
            .iter()
            .find_map(|(control, handle)| handle.is_focused(window).then_some(*control))
    }
}

/// What a section asked twice draws now, with how its live words reach a screen reader.
struct TwiceShown {
    which: Twice,
    section: Section,
    is_line_spoken: bool,
    /// The announcement made as the arm began, and whether it reaches the reader yet.
    announcement: Option<(String, bool)>,
}

/// What the viewer's part of the page draws now, with whether its failure line is spoken yet.
struct ViewerShown {
    shown: Shown,
    is_failure_spoken: bool,
}

pub struct SettingsPage {
    /// Each Appearance option's focus handle, kept for the page's life so a state change never
    /// takes the keyboard's place away; only its group's option in use is a Tab stop, set again
    /// in every drawing ([`model::tab_stop`]).
    focus: HashMap<Slot, FocusHandle>,
    /// Each viewer control's focus handle, made as it is first drawn and kept for the page's
    /// life; a radio group's options are Tab stops only at its choice.
    viewer_focus: HashMap<Key, FocusHandle>,
    /// Dropdown trigger focus handles for viewer menus with 5+ options.
    menu_triggers: HashMap<SettingId, FocusHandle>,
    /// Currently expanded viewer dropdown menu, if any.
    open_menu: Option<SettingId>,
    menu_scroll: ScrollHandle,
    menu_option_bounds: Rc<RefCell<HashMap<usize, Bounds<Pixels>>>>,
    updates_focus: FocusHandle,
    check_focus: FocusHandle,
    /// The updater, which the home window keeps: Check for Updates… asks it, and its button
    /// says what it is doing.
    updates: Entity<UpdateRunner>,
    /// Where each control was last prepainted.
    spots: Rc<RefCell<HashMap<Spot, Bounds<Pixels>>>>,
    scroll: ScrollHandle,
    /// The runner of the hub's pages (used by Reset Quality for Every Device).
    hub: Entity<HubRunner>,
    editor: Entity<ViewerSettingsEditor>,
    reset_all: AskedTwice,
    /// The keyboard moved by code: what holds it is scrolled into view once it has its place.
    should_reveal: bool,
    viewer_failure_words: HeldWords,
    prefs_failure_words: HeldWords,
    /// Which failure lines the last drawing held: one that is new shrinks the scroll area, and
    /// the control that holds the keyboard is shown again.
    failures: Failures,
    _subscriptions: Vec<Subscription>,
}

impl SettingsPage {
    pub fn new(
        hub: Entity<HubRunner>,
        updates: Entity<UpdateRunner>,
        faults: Faults,
        settings_root: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = [Group::Theme, Group::Mono, Group::TextSize]
            .into_iter()
            .flat_map(|group| (0..group.len()).map(move |position| (group, position)))
            .map(|slot| (slot, cx.focus_handle()))
            .collect();
        let editor = cx.new(|_| ViewerSettingsEditor::new(faults, settings_root));
        let subscriptions = vec![
            cx.observe_global_in::<Appearance>(window, |page, window, cx| {
                page.disarm(window, cx);
                cx.notify();
            }),
            cx.observe_in(&editor, window, |page, _, window, cx| {
                page.disarm(window, cx);
                cx.notify();
            }),
            cx.observe(&hub, |_, _, cx| cx.notify()),
            cx.observe(&updates, |_, _, cx| cx.notify()),
        ];
        let reset_all = AskedTwice::new(cx.focus_handle(), cx);
        Self {
            focus,
            viewer_focus: HashMap::new(),
            menu_triggers: HashMap::new(),
            open_menu: None,
            menu_scroll: ScrollHandle::new(),
            menu_option_bounds: Rc::default(),
            updates_focus: cx.focus_handle().tab_stop(true),
            check_focus: cx.focus_handle().tab_stop(true),
            updates,
            spots: Rc::default(),
            scroll: ScrollHandle::new(),
            hub,
            editor,
            reset_all,
            should_reveal: false,
            viewer_failure_words: HeldWords::default(),
            prefs_failure_words: HeldWords::default(),
            failures: Failures::default(),
            _subscriptions: subscriptions,
        }
    }

    /// The router showed the page: the viewer's settings are read again (the first time, the
    /// editor starts).
    pub fn shown(&mut self, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| editor.page_shown(cx));
    }

    /// Scrolls the page so the control that holds the keyboard shows whole, by the places the
    /// controls had when last prepainted; for an arm's Cancel and second press, in the footer
    /// under the column, its armed block shows (whole where it fits, else from its question).
    /// Nothing moves when no control of the page holds it or it shows.
    pub fn reveal_focused(&mut self, window: &Window, cx: &mut Context<Self>) {
        let mut moved = false;
        if let Some(open_id) = self.open_menu
            && let Some((focused_id, index)) = self.focused_viewer(window)
            && focused_id == open_id
            && let Some(place) = self.menu_option_bounds.borrow().get(&index).copied()
            && let Some(shift) = shift_to_show(span(place), span(self.menu_scroll.bounds()))
        {
            let offset = self.menu_scroll.offset();
            self.menu_scroll
                .set_offset(point(offset.x, offset.y + px(shift)));
            moved = true;
        }
        if let Some(place) = self.focused_bounds(window, cx)
            && let Some(shift) = shift_to_show(span(place), span(self.scroll.bounds()))
        {
            let offset = self.scroll.offset();
            self.scroll
                .set_offset(point(offset.x, offset.y + px(shift)));
            moved = true;
        }
        if moved {
            cx.notify();
        }
    }

    /// Where the control that holds the keyboard was last prepainted.
    fn focused_bounds(&self, window: &Window, cx: &Context<Self>) -> Option<Bounds<Pixels>> {
        let spot = self.focused_spot(window, cx)?;
        self.spots.borrow().get(&spot).copied()
    }

    fn focused_spot(&self, window: &Window, cx: &Context<Self>) -> Option<Spot> {
        let option = self
            .focus
            .iter()
            .find_map(|(slot, handle)| handle.contains_focused(window, cx).then_some(*slot));
        if let Some(slot) = option {
            return Some(Spot::Appearance(slot));
        }
        if let Some(key) = self.focused_viewer(window) {
            return Some(Spot::Viewer(key));
        }
        if let Some(id) = self
            .menu_triggers
            .iter()
            .find_map(|(id, handle)| handle.is_focused(window).then_some(*id))
        {
            return Some(Spot::ViewerMenu(id));
        }
        if self.updates_focus.is_focused(window) {
            return Some(Spot::Updates);
        }
        if self.check_focus.is_focused(window) {
            return Some(Spot::CheckNow);
        }
        if self.reset_all.heading.is_focused(window) {
            Some(Spot::Heading(Twice::ResetAll))
        } else {
            self.reset_all
                .focused(window)
                .map(|_| Spot::Controls(Twice::ResetAll))
        }
    }

    /// The viewer control that holds the keyboard, if one does, drawn now or not.
    fn focused_viewer(&self, window: &Window) -> Option<Key> {
        self.viewer_focus
            .iter()
            .find_map(|(key, handle)| handle.is_focused(window).then_some(*key))
    }

    /// Retry on the failure line: the choices that could not be saved are saved again, once
    /// the arm, if one stands, has gone.
    fn retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.disarm(window, cx);
        appearance::retry_failed_saves(cx);
    }

    /// Handles Escape on Settings: closes an open dropdown menu first, then cancels any open
    /// inline confirmation. Returns true if an interaction was dismissed (stay on Settings).
    pub fn cancel_open_interaction(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(id) = self.open_menu {
            self.close_menu(id, window, cx);
            return true;
        }
        let act = reset_all::disarm(&self.hub.read(cx).hub_now().reset_all_view());
        if let Some(act) = act {
            self.press_twice(Twice::ResetAll, Control::Cancel, act, window, cx);
            return true;
        }
        false
    }

    pub fn disarm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.open_menu.take()
            && self
                .focused_viewer(window)
                .is_some_and(|(focused_id, _)| focused_id == id)
            && let Some(trigger) = self.menu_triggers.get(&id).cloned()
        {
            window.focus(&trigger, cx);
        }
        let act = reset_all::disarm(&self.hub.read(cx).hub_now().reset_all_view());
        if let Some(act) = act {
            self.hub.update(cx, |hub, cx| {
                hub.act(Page::Settings, act, "", "", window, cx)
            });
        }
    }

    fn active_menu_option(&self, id: SettingId, cx: &Context<Self>) -> usize {
        self.editor
            .read(cx)
            .shown()
            .row(id)
            .map_or(0, |row| row.control.tab_stop())
    }

    pub(super) fn open_menu_for(
        &mut self,
        id: SettingId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.disarm(window, cx);
        self.open_menu = Some(id);
        self.menu_option_bounds.borrow_mut().clear();
        self.menu_scroll.set_offset(point(px(0.), px(0.)));
        let active = self.active_menu_option(id, cx);
        if let Some(option) = self.viewer_focus.get(&(id, active)).cloned() {
            window.focus(&option, cx);
            self.should_reveal = true;
        } else if let Some(trigger) = self.menu_triggers.get(&id).cloned() {
            window.focus(&trigger, cx);
            self.should_reveal = true;
        }
        cx.notify();
    }

    pub(super) fn close_menu(
        &mut self,
        id: SettingId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.open_menu == Some(id) {
            self.open_menu = None;
        }
        if let Some(trigger) = self.menu_triggers.get(&id).cloned() {
            window.focus(&trigger, cx);
            self.should_reveal = true;
        }
        cx.notify();
    }

    pub(super) fn focus_menu_option(
        &mut self,
        id: SettingId,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(option) = self.viewer_focus.get(&(id, index)).cloned() {
            window.focus(&option, cx);
            self.should_reveal = true;
            cx.notify();
        }
    }

    pub(super) fn focus_active_menu_option(
        &mut self,
        id: SettingId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active = self.active_menu_option(id, cx);
        self.focus_menu_option(id, active, window, cx);
    }

    /// Toggles the dropdown menu for a viewer setting with 5+ options.
    pub(super) fn toggle_menu(
        &mut self,
        id: SettingId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.open_menu == Some(id) {
            self.close_menu(id, window, cx);
        } else {
            self.open_menu_for(id, window, cx);
        }
    }

    /// Picks an option from an open dropdown menu, closes it, and returns focus to its trigger.
    pub(super) fn pick_menu_option(
        &mut self,
        id: SettingId,
        press: Press,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.disarm(window, cx);
        self.open_menu = None;
        if let Some(trigger) = self.menu_triggers.get(&id).cloned() {
            window.focus(&trigger, cx);
        }
        self.editor
            .update(cx, |editor, cx| editor.press(&press, cx));
        cx.notify();
    }

    /// What `which` draws now.
    fn section(&self, which: Twice, cx: &Context<Self>) -> Section {
        let hub = self.hub.read(cx).hub_now();
        match which {
            Twice::ResetAll => reset_all::section(&hub.reset_all_view()),
        }
    }

    /// The announcement to make while `which`'s confirmation stands.
    fn fresh_announcement(&self, which: Twice, cx: &Context<Self>) -> Option<String> {
        let hub = self.hub.read(cx).hub_now();
        match which {
            Twice::ResetAll => reset_all::announcement(&hub.reset_all_view()),
        }
    }

    fn twice(&self, which: Twice) -> &AskedTwice {
        match which {
            Twice::ResetAll => &self.reset_all,
        }
    }

    fn twice_mut(&mut self, which: Twice) -> &mut AskedTwice {
        match which {
            Twice::ResetAll => &mut self.reset_all,
        }
    }

    fn focus_target(
        &mut self,
        which: Twice,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let twice = self.twice(which);
        let handle = match target {
            Target::Arm => twice.focus[&Control::Arm].clone(),
            Target::Cancel => twice.focus[&Control::Cancel].clone(),
            Target::Heading => twice.heading.clone(),
        };
        window.focus(&handle, cx);
        self.should_reveal = true;
    }

    /// A press of `which`'s `control`, whose button names `act`: the hub hears the act, and the
    /// keyboard goes where [`focus_after`] says for that press.
    fn press_twice(
        &mut self,
        which: Twice,
        control: Control,
        act: Act,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hub.update(cx, |hub, cx| {
            hub.act(Page::Settings, act, "", "", window, cx)
        });
        let now = self.section(which, cx);
        if let Some(target) = focus_after(armed::pressed(control), Some(control), &now) {
            self.focus_target(which, target, window, cx);
        }
        cx.notify();
    }

    /// A press of a viewer control, drawn as `key`: the arm goes first, the keyboard is put on
    /// the control (a screen reader's Click and an arrow key do not move it there by
    /// themselves), and the editor makes the press where its row still draws it.
    fn press_viewer(
        &mut self,
        key: Key,
        press: Press,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.disarm(window, cx);
        if let Some(handle) = self.viewer_focus.get(&key).cloned()
            && !handle.is_focused(window)
        {
            window.focus(&handle, cx);
            self.should_reveal = true;
        }
        self.editor
            .update(cx, |editor, cx| editor.press(&press, cx));
        cx.notify();
    }

    /// A press of an Appearance option, by a click, Enter, Space, a screen reader's Click or an
    /// arrow key: the arm goes first, the keyboard is put on the option (a screen reader's Click
    /// and an arrow key do not move it there by themselves) and shown, and the choice is made.
    fn press_appearance(
        &mut self,
        slot: Slot,
        choice: Choice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.disarm(window, cx);
        if let Some(handle) = self.focus.get(&slot).cloned()
            && !handle.is_focused(window)
        {
            window.focus(&handle, cx);
            self.should_reveal = true;
        }
        appearance::choose(choice, cx);
    }

    /// Sets which Appearance option of each group Tab reaches: the one in use.
    fn keep_appearance_focus(&mut self, shown: &Model) {
        for ((group, position), handle) in &mut self.focus {
            let stop = model::tab_stop(shown, *group);
            *handle = handle.clone().tab_stop(*position == stop);
        }
    }

    /// The update check's switch was turned to `is_on`, once the arm has gone.
    fn press_updates(&mut self, is_on: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.disarm(window, cx);
        appearance::choose(Choice::CheckForUpdates(is_on), cx);
    }

    /// Check for Updates…: a check on request, once the arm has gone. The button is disabled
    /// while the check runs but keeps the keyboard it holds ([`crate::kit::Kit::button_with`]),
    /// so the keyboard is on it, enabled again, when the answer comes. A screen reader's Click
    /// does not move the keyboard there by itself, so the press does.
    fn press_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.disarm(window, cx);
        if !self.check_focus.is_focused(window) {
            window.focus(&self.check_focus, cx);
            self.should_reveal = true;
        }
        self.updates
            .update(cx, |updates, cx| updates.check(true, cx));
        cx.notify();
    }

    /// A change by itself (the arm ran out, a status landed, a run moved on) moves the
    /// keyboard of `which` as [`focus_after`] says, in this drawing, before the control that
    /// held it is gone.
    fn follow(
        &mut self,
        which: Twice,
        section: &Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let at = self.twice(which).focused(window);
        if let Some(target) = focus_after(Cause::Redrawn, at, section) {
            self.focus_target(which, target, window, cx);
        }
    }

    /// Makes the focus handle of every viewer control drawn now that has none, sets which are
    /// Tab stops, and, where the option that held the keyboard is no longer drawn, gives it to
    /// its group's choice.
    fn keep_viewer_focus(&mut self, shown: &Shown, window: &mut Window, cx: &mut Context<Self>) {
        for row in shown.groups().iter().flat_map(|group| &group.rows) {
            let stop = row.control.tab_stop();
            let count = match &row.control {
                viewer::RowControl::Switch { .. } => 1,
                viewer::RowControl::Choices { options, .. } => options.len(),
            };
            let is_dropdown = matches!(
                &row.control,
                viewer::RowControl::Choices { options, .. }
                    if options.len() > viewer_paint::DROPDOWN_THRESHOLD
            );
            if is_dropdown {
                self.menu_triggers
                    .entry(row.id)
                    .or_insert_with(|| cx.focus_handle().tab_stop(true));
            } else if self.open_menu == Some(row.id) {
                self.open_menu = None;
            }
            for index in 0..count {
                let handle = self
                    .viewer_focus
                    .entry((row.id, index))
                    .or_insert_with(|| cx.focus_handle());
                *handle = handle.clone().tab_stop(!is_dropdown && index == stop);
            }
        }
        let Some(to) = self
            .focused_viewer(window)
            .and_then(|held| viewer::keyboard_after(held, shown))
        else {
            return;
        };
        let Some(handle) = self.viewer_focus.get(&to).cloned() else {
            return;
        };
        window.focus(&handle, cx);
        self.should_reveal = true;
    }

    /// What `which` draws in this drawing at `at`, its new live words held until the keyboard
    /// has settled.
    fn speak_twice(
        &mut self,
        which: Twice,
        section: Section,
        at: Moment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TwiceShown {
        let fresh = self.fresh_announcement(which, cx);
        let twice = self.twice_mut(which);
        let kept = twice.announcement.take();
        twice.announcement = fresh.map(|fresh| kept.unwrap_or(fresh));
        let live_line = section
            .line
            .as_ref()
            .filter(|line| line.is_live)
            .map(|line| line.words.as_str());
        let line = twice.line_words.speak(live_line, at);
        let announced = twice
            .announcement_words
            .speak(twice.announcement.as_deref(), at);
        let announcement = twice
            .announcement
            .clone()
            .map(|words| (words, announced == Speak::Now));
        live::wake(&line, at, window, cx);
        live::wake(&announced, at, window, cx);
        TwiceShown {
            which,
            is_line_spoken: line == Speak::Now,
            announcement,
            section,
        }
    }

    /// What the page draws of its live parts in this drawing. A change the hub or the editor
    /// made by itself moves the keyboard first, in this drawing, before the control that held
    /// it is gone; a new live sentence is said once the keyboard has settled after its last
    /// move, by a press, by this drawing or by the person (`crate::live`).
    fn live(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Model, ViewerShown, bool, TwiceShown) {
        let shown = self.editor.read(cx).shown();
        let appearance = appearance_model(window, cx);
        self.keep_appearance_focus(&appearance);
        let reset_all = self.section(Twice::ResetAll, cx);
        self.keep_viewer_focus(&shown, window, cx);
        self.follow(Twice::ResetAll, &reset_all, window, cx);
        // After this drawing's own moves.
        let at = Keyboard::moment(window, cx);
        let failure = match &shown {
            Shown::Read { failure, .. } => *failure,
            Shown::Waiting | Shown::Unavailable => None,
        };
        let failures = Failures {
            prefs: appearance.has_failed_save,
            viewer: failure.is_some(),
        };
        let is_failure_new = failures.is_new_since(std::mem::replace(&mut self.failures, failures));
        if std::mem::take(&mut self.should_reveal) || is_failure_new {
            cx.on_next_frame(window, |page, window, cx| page.reveal_focused(window, cx));
        }
        let spoken = self.viewer_failure_words.speak(failure, at);
        live::wake(&spoken, at, window, cx);
        let prefs_failure = appearance
            .has_failed_save
            .then_some(interface::PREFS_NOT_SAVED);
        let prefs_spoken = self.prefs_failure_words.speak(prefs_failure, at);
        live::wake(&prefs_spoken, at, window, cx);
        let viewer = ViewerShown {
            shown,
            is_failure_spoken: spoken == Speak::Now,
        };
        let reset_all = self.speak_twice(Twice::ResetAll, reset_all, at, window, cx);
        (appearance, viewer, prefs_spoken == Speak::Now, reset_all)
    }
}

/// What the Appearance section shows now, from the preferences the app holds and the system's
/// text size where it owns it.
fn appearance_model(window: &Window, cx: &Context<SettingsPage>) -> Model {
    let appearance = cx.global::<Appearance>();
    let resolved = appearance.resolved(window);
    model(
        appearance.prefs(),
        appearance.has_read_prefs(),
        resolved
            .is_text_size_from_os()
            .then(|| resolved.text_scale()),
        appearance.has_failed_save(),
    )
}

/// The vertical stretch `bounds` covers.
fn span(bounds: Bounds<Pixels>) -> Span {
    Span {
        top: f32::from(bounds.top()),
        bottom: f32::from(bounds.bottom()),
    }
}

impl Render for SettingsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (shown, viewer, is_prefs_failure_spoken, reset_all) = self.live(window, cx);
        let appearance = cx.global::<Appearance>();
        let resolved = appearance.resolved(window);
        let faces = appearance.faces();
        let updates = paint::Updates {
            is_on: appearance.prefs().check_for_updates,
            is_open: appearance.has_read_prefs(),
            check: self.updates.read(cx).check_button(),
        };
        // The layout follows the window's width in rem, so a larger text size narrows it too.
        let is_narrow =
            layout::is_narrow(frame::content_width(window), f32::from(window.rem_size()));
        let drawn = paint::Drawn {
            appearance: &shown,
            viewer: &viewer,
            is_prefs_failure_spoken,
            reset_all: &reset_all,
            updates,
        };
        paint::Paint::new(resolved, faces, is_narrow, window.focused(cx)).page(self, &drawn, cx)
    }
}
