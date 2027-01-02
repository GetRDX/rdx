//! The home window: the sidebar, and beside it the page the sidebar's tabs choose. The Computers
//! page has the page title, this computer's host status strip, the search field with
//! Show Groups… and Refresh after it (`list_controls`) and the computer list, and the Connect seam
//! ([`crate::connect`]) behind each row, whose More… opens the device sheet
//! (`device_sheet`, [`crate::device_sheet`]); the Guest Links page is [`crate::guest_links`], the
//! Settings page is [`crate::settings`], the
//! Account page draws the hub's Account blocks (`account`) and the This PC page This PC's
//! (`this_pc`). All are drawn in the Grid look from `rdx_app::look` with every colour from the resolver
//! ([`crate::appearance`]). The window is the router: [`Home::show_page`] is the one way a
//! page is shown, it tells the hub's runner which page is on screen, and what the Computers
//! page holds lives on while another page shows.
//!
//! The window's menu commands and keys (Paste Guest Link, Find, the Go pages, Escape on Settings)
//! are `actions`, and when each is available is [`crate::commands`].
//!
//! Accessibility follows the patterns phase 0's walkthrough passed under VoiceOver, Orca and
//! Narrator: one spoken name per row, each section's rows in a list of their own, headings with
//! levels and a text run, disabled controls marked disabled and left out of the Tab order, live
//! regions told or ambient by what caused their words, a focus ring that is always reserved, and
//! the search field focused at launch so the window's content is reachable with nothing clicked.

mod account;
mod actions;
mod announced;
mod code_sheet;
mod device_sheet;
mod hub_events;
mod list_controls;
mod paint;
mod pairing;
mod this_pc;
mod told_lines;
mod updates;
mod welcome;

use crate::appearance::{self, Appearance};
use crate::blocks::Fields;
use crate::connect::{ConnectUpdate, Connector, Connects, to_join};
use crate::directory;
use crate::faults::Faults;
use crate::frame;
use crate::guest_links::GuestLinksPage;
use crate::hub::HubRunner;
use crate::layout;
use crate::list::{List, Snapshot, list_view};
use crate::live;
use crate::pages::{self, Recovery};
use crate::pairing::entry::EntryThread;
use crate::pairing::hold::Hold;
use crate::pairing::paired::{PairedFocus, Settle};
use crate::pairing::state::Pairings;
use crate::reveal::{Span, shift_to_show_row};
use crate::settings::SettingsPage;
use crate::sheet::Modal;
use crate::told::{self, paint::Place};
use crate::updates::CardVoice;
use crate::updates::paint::CardFocus;
use crate::updates::runner::UpdateRunner;
use announced::Announced;
use gpui::{
    App, AppContext, Bounds, Context, Entity, FocusHandle, Focusable, IntoElement, Pixels, Render,
    Role, ScrollEvent, ScrollHandle, SharedString, Subscription, Task, Window, px,
};
use gpui_base::input::{InputAccessibility, InputEditorStyle, InputEvent, InputState};
use rdx_app_chrome::connect::ConnectState;
use rdx_app_chrome::home::action_for;
use rdx_app_chrome::hub::Page;
use rdx_app_chrome::list_load::{Face, ListRetry};
use rdx_app_chrome::skeleton;
use rdx_control::app_bridge::AppId;
use rdx_control::interface::UpdateFailure;
use rdx_viewer_core::facade::{
    DeviceDirectory, GivenNames, ListRead, LocalNetworkAlert, PlatformServices,
};
use rdx_words::{app, interface};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

gpui::actions!(
    rdx_interface,
    [
        FocusNext,
        FocusPrev,
        ShowWelcome,
        PasteGuestLink,
        FindComputer,
        RefreshComputers,
        LeaveSettings,
        GoComputers,
        GoThisComputer,
        GoGuestLinks,
        GoAccount,
        CheckForUpdates
    ]
);

/// The key context the home window's bindings are given in.
pub const KEY_CONTEXT: &str = "Home";

/// What the app builds the home window with.
pub struct HomeParts {
    pub faults: Faults,
    pub platform: Option<Arc<dyn PlatformServices>>,
    /// Where a row's Connect sends its request: the seam the connect session implements.
    pub connector: Box<dyn Connector>,
    /// What the connector tells of each join.
    pub updates: async_channel::Receiver<ConnectUpdate>,
    /// The runner of the hub's pages (This PC, Account, Settings, the Welcome).
    pub hub: Entity<HubRunner>,
    /// The update this window asked for, which did not go through after the window closed for
    /// it: `rdx update` opened it again with that failure (`--update-failed`).
    pub update_failed: Option<UpdateFailure>,
}

/// All Tab-stop focus handles owned by one computer row on the Computers page.
pub(super) struct RowFocus {
    pub(super) lead: FocusHandle,
    pub(super) track: FocusHandle,
    pub(super) go: FocusHandle,
    pub(super) apps: FocusHandle,
    pub(super) more: FocusHandle,
    pub(super) cancel: FocusHandle,
    pub(super) retry: FocusHandle,
    pub(super) dismiss: FocusHandle,
}

impl RowFocus {
    fn new(cx: &mut Context<Home>) -> Self {
        Self {
            lead: cx.focus_handle().tab_stop(true),
            track: cx.focus_handle().tab_stop(true),
            go: cx.focus_handle().tab_stop(true),
            apps: cx.focus_handle().tab_stop(true),
            more: cx.focus_handle().tab_stop(true),
            cancel: cx.focus_handle().tab_stop(true),
            retry: cx.focus_handle().tab_stop(true),
            dismiss: cx.focus_handle().tab_stop(true),
        }
    }

    fn holds(&self, window: &Window) -> bool {
        [
            &self.lead,
            &self.track,
            &self.go,
            &self.apps,
            &self.more,
            &self.cancel,
            &self.retry,
            &self.dismiss,
        ]
        .into_iter()
        .any(|handle| handle.is_focused(window))
    }
}

pub struct Home {
    /// The page the pane shows, and the one the runner is told is on screen while no sheet or
    /// the Welcome covers the window.
    page: Page,
    /// The Settings page, kept for the window's life.
    settings: Entity<SettingsPage>,
    /// The Guest Links page, kept for the window's life.
    guest_links: Entity<GuestLinksPage>,
    /// The Account page, kept for the window's life.
    account: account::AccountPage,
    /// The This PC page, kept for the window's life.
    this_pc: this_pc::ThisPcPage,
    /// Each sidebar tab's focus handle, in the order of [`pages::TABS`], so the keyboard can be put
    /// on a tab and a lost focus can come back to the selected one.
    tab_focus: Vec<FocusHandle>,
    directory: Option<Arc<DeviceDirectory>>,
    platform: Option<Arc<dyn PlatformServices>>,
    /// Reads the directory on each of its wakes, and hands each of its pairing states to the
    /// sheet; replaced with the directory.
    directory_wakes: Option<Task<()>>,
    directory_pairing: Option<Task<()>>,
    /// The pairing sheets ([`crate::pairing`]): what the core said of them, the entry's thread
    /// of the one it speaks for, the `pairing-hold` fault, and the sheet's focus.
    pairings: Pairings,
    pairing_entry: Option<EntryThread>,
    pairing_hold: Hold,
    pairing_release: Option<Task<()>>,
    /// Where an entry's thread says the core did not begin it.
    pairing_refusals: async_channel::Sender<u64>,
    /// The row the shown sheet was opened from, with what finds its pairing's saved row (the
    /// addresses it announced and the rows listed at the press); then, once it paired, the wait
    /// for that row while the search field holds the keyboard, and what a pass settled.
    pairing_from: Option<(String, PairedFocus)>,
    paired_focus: Option<PairedFocus>,
    paired_settle: Option<Settle>,
    modal: Modal,
    code_focus: FocusHandle,
    /// The "Pair a new device" sheet: this computer's own code ([`crate::code_sheet`]).
    code_cover: code_sheet::CodeCover,
    /// The Welcome, over the whole window ([`crate::welcome`]).
    welcome: welcome::WelcomeCover,
    list: List,
    /// Refresh, Show Groups… and its sheet ([`list_controls`]).
    list_controls: list_controls::ListControls,
    /// The sheet a row's More… opens ([`device_sheet`]).
    device_sheet: device_sheet::DeviceSheetUi,
    /// The names given to machines on this computer, where the window found a settings folder:
    /// a row shows its given name as its title. Read once off the main thread as the window
    /// starts, and None until then.
    given_names: Option<Arc<GivenNames>>,
    given_name_cache: HashMap<String, String>,
    /// What the latest snapshot says of macOS's Local Network answer, where there is something
    /// to do about it: the Computers page's banner.
    local_network: Option<LocalNetworkAlert>,
    search: Entity<InputState>,
    search_text: String,
    connects: Connects,
    connector: Box<dyn Connector>,
    /// Kept for the window's life: the runner lets go of its jobs' processes as it goes. Every
    /// surface that draws a hub page reads it, and its events reach [`Home::on_hub_event`].
    hub: Entity<HubRunner>,
    /// The hub's text fields, made once with the window and kept for its life.
    fields: Fields,
    /// What the hub told that no other line took (`crate::told`): drawn at the foot of the page
    /// or in the Welcome's footer, and cleared by the next press or when the screen changes.
    told: told::Told,
    faults: Faults,
    /// A Paste Guest Link is handing its link to the RDX app: no second paste starts meanwhile.
    is_pasting: bool,
    /// The updater ([`crate::updates`]), made as the window opens and kept for its life: its
    /// card is drawn at the foot of the pane, and Settings' Check for Updates… asks it too.
    updates: Entity<UpdateRunner>,
    update_focus: CardFocus,
    card_voice: CardVoice,
    /// The last drawing drew the update card.
    had_card: bool,
    /// The update failed in this window: the next drawing of the card gives its update button
    /// the keyboard ([`Home::update_card_element`]).
    should_focus_failed_card: bool,
    /// The window's own focus, on its root: what the window's bindings are reached through
    /// when nothing in it holds the keyboard, and where a lost focus is looked for from.
    root_focus: FocusHandle,
    /// Each listed row's focus handles by row id.
    row_focus: HashMap<String, RowFocus>,
    /// Each row's bounds as last prepainted, so a row Tab reaches is scrolled into view.
    row_bounds: Rc<RefCell<HashMap<String, Bounds<Pixels>>>>,
    /// Where each row's join line (progress, opened or failure with Retry and Dismiss) was last
    /// prepainted, by row id. Emptied as each render begins, so a row whose line went keeps no
    /// entry.
    line_bounds: Rc<RefCell<HashMap<String, Bounds<Pixels>>>>,
    list_scroll: ScrollHandle,
    /// The window's monotonic clock starts here; every moment the list is given is in
    /// milliseconds since.
    opened: Instant,
    pulse: skeleton::Clock,
    /// The latest "computers found" or "Paired with …", kept in its ambient live region.
    announced: Announced,
    /// The next redraw the list asked for: when, and the timer that brings it.
    wake: Option<(u64, Task<()>)>,
    /// The `list-slow` fault's one deferred read.
    slow_read: Option<Task<()>>,
    /// A pass, a join's change or a press changed the list since the last frame: once the rows
    /// have their new places, the row that holds the keyboard is scrolled into view.
    should_reveal_focus: bool,
    /// The list keeps the row that holds the keyboard in full view, with whatever line is under
    /// it, whenever that block may have changed: a press of Connect, Retry or Dismiss, a join
    /// update that changes a row's state, a pass, or a Tab move. A block already in full view does
    /// not move. Once the person scrolls the list themselves, the window stops moving it of its
    /// own accord until their next press of a row's button or their next Tab move (issue 642).
    is_following_keyboard: bool,
    /// The rows' join lines and the pairing sheet's told line, held until the keyboard has
    /// settled ([`told_lines`]).
    told_lines: told_lines::ToldLines,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Home {
    pub fn new(parts: HomeParts, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            let mut search = InputState::new(window, cx).placeholder(app::SEARCH);
            search.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some(interface::SEARCH_COMPUTERS.into()))
                    .with_placeholder(Some(app::SEARCH.into())),
            );
            search
        });
        let fields = Fields::new(window, cx);
        let mut subscriptions = vec![
            cx.subscribe_in(&search, window, Self::on_search),
            cx.observe_window_appearance(window, |_, _, cx| appearance::appearance_changed(cx)),
            // The title bar of the window's own frame follows the desktop's button layout.
            cx.observe_button_layout_changed(window, |_, _, cx| cx.notify()),
            cx.observe_global_in::<Appearance>(window, |home, window, cx| {
                home.disarm_on_look_change(window, cx);
                home.apply_appearance(window, cx)
            }),
            cx.on_focus_lost(window, |home, window, cx| home.recover_focus(window, cx)),
            cx.subscribe_in(&parts.hub, window, Self::on_hub_event),
            cx.observe(&parts.hub, |_, _, cx| cx.notify()),
        ];
        // The timed checks count from the home window's opening.
        let update_runner = cx.new(|cx| UpdateRunner::new(parts.faults, cx));
        subscriptions.push(cx.subscribe_in(&update_runner, window, Self::on_update_event));
        subscriptions.push(cx.observe(&update_runner, |_, _, cx| cx.notify()));
        // After the subscription, which hears what this check tells.
        if let Some(failure) = parts.update_failed {
            update_runner.update(cx, |runner, cx| runner.after_failed_update(failure, cx));
        }
        for (field, input) in fields.each() {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |home, _, event, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        home.field_entered(field, window, cx);
                    }
                },
            ));
        }
        let updates = parts.updates;
        let (pairing_refusals, refused) = async_channel::unbounded();
        let tasks = vec![
            cx.spawn(async move |home, cx| {
                while let Ok(update) = updates.recv().await {
                    let applied = home.update(cx, |home, cx| {
                        if home.connects.apply(update) {
                            home.should_reveal_focus = true;
                        }
                        cx.notify();
                    });
                    if applied.is_err() {
                        break;
                    }
                }
            }),
            cx.spawn(async move |home, cx| {
                while let Ok(generation) = refused.recv().await {
                    let applied = home.update(cx, |home, cx| home.pairing_refused(generation, cx));
                    if applied.is_err() {
                        break;
                    }
                }
            }),
        ];
        // Nothing holds focus at launch, so Tab would do nothing until a click: the search
        // field takes it, and the window's content is reachable at once (G-1 item 8).
        window.focus(&search.focus_handle(cx), cx);
        let settings_root = parts
            .platform
            .as_ref()
            .and_then(|platform| platform.settings_root());
        let settings = cx.new(|cx| {
            SettingsPage::new(
                parts.hub.clone(),
                update_runner.clone(),
                parts.faults,
                settings_root,
                window,
                cx,
            )
        });
        let guest_links = cx.new(|cx| GuestLinksPage::new(parts.hub.clone(), window, cx));
        let guest_paste_sub = cx.subscribe(
            &guest_links,
            |home: &mut Self, _, event: &crate::guest_links::GuestLinksEvent, cx| match event {
                crate::guest_links::GuestLinksEvent::PasteLink => home.paste_guest_link(cx),
            },
        );
        subscriptions.push(guest_paste_sub);
        let tab_focus = pages::TABS
            .iter()
            .map(|_| cx.focus_handle().tab_stop(true))
            .collect();
        let mut home = Self {
            page: Page::Devices,
            settings,
            guest_links,
            account: account::AccountPage::new(cx),
            this_pc: this_pc::ThisPcPage::new(cx),
            tab_focus,
            directory: None,
            platform: parts.platform,
            directory_wakes: None,
            directory_pairing: None,
            pairings: Pairings::default(),
            pairing_entry: None,
            pairing_hold: Hold::new(parts.faults.pairing_hold_ms()),
            pairing_release: None,
            pairing_refusals,
            pairing_from: None,
            paired_focus: None,
            paired_settle: None,
            modal: Modal::new(cx),
            code_focus: cx.focus_handle().tab_stop(true),
            code_cover: code_sheet::CodeCover::new(cx),
            welcome: welcome::WelcomeCover::new(cx),
            list: List::unavailable(),
            list_controls: list_controls::ListControls::new(cx),
            device_sheet: device_sheet::DeviceSheetUi::new(window, cx),
            given_names: None,
            given_name_cache: HashMap::new(),
            local_network: None,
            search,
            search_text: String::new(),
            connects: Connects::default(),
            connector: parts.connector,
            fields,
            told: told::Told::default(),
            hub: parts.hub,
            faults: parts.faults,
            is_pasting: false,
            updates: update_runner,
            update_focus: updates::card_focus(cx),
            card_voice: CardVoice::default(),
            had_card: false,
            should_focus_failed_card: false,
            root_focus: cx.focus_handle(),
            row_focus: HashMap::new(),
            row_bounds: Rc::default(),
            line_bounds: Rc::default(),
            list_scroll: ScrollHandle::new(),
            opened: Instant::now(),
            pulse: skeleton::Clock::default(),
            announced: Announced::default(),
            wake: None,
            slow_read: None,
            should_reveal_focus: false,
            is_following_keyboard: true,
            told_lines: told_lines::ToldLines::default(),
            _tasks: tasks,
            _subscriptions: subscriptions,
        };
        home.start_directory(window, cx);
        // The runner reads and follows what the page on screen shows (Computers' Show Pairing
        // Code reads this computer's host). Told before the look is applied, which may open the
        // Welcome over it.
        home.show_on_screen(cx);
        home.apply_appearance(window, cx);
        home
    }

    fn now(&self) -> u64 {
        u64::try_from(self.opened.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Starts the directory (again, for a Retry where it never started) and waits from now. The
    /// sheets of a directory that is replaced go with it.
    fn start_directory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(old) = self.directory.take() {
            old.close();
        }
        self.directory_wakes = None;
        self.directory_pairing = None;
        self.forget_pairings(window, cx);
        let Some(started) = directory::start(self.platform.take()) else {
            self.list = List::unavailable();
            self.note_local_network(ListRead::Waiting, None, cx);
            cx.notify();
            return;
        };
        self.list = List::waiting(!cx.reduce_motion(), self.now());
        if self.given_names.is_none()
            && let Some(root) = started.settings_root
        {
            self.load_given_names(root, cx);
        }
        self.directory = Some(started.directory);
        let woken = started.wakes;
        self.directory_wakes = Some(cx.spawn_in(window, async move |home, cx| {
            while woken.recv().await.is_ok() {
                let read = home.update_in(cx, |home, window, cx| {
                    home.reload(cx);
                    home.follow_directory(window, cx);
                    if home.welcome.is_open
                        && home.hub.read(cx).hub().step() == rdx_app_chrome::hub::Step::Tailscale
                    {
                        home.hub.read(cx).refresh_tailscale_health();
                    }
                });
                if read.is_err() {
                    break;
                }
            }
        }));
        let told = started.pairing;
        self.directory_pairing = Some(cx.spawn_in(window, async move |home, cx| {
            while let Ok(state) = told.recv().await {
                let applied =
                    home.update_in(cx, |home, window, cx| home.pairing_told(state, window, cx));
                if applied.is_err() {
                    break;
                }
            }
        }));
        self.reload(cx);
    }

    /// Reads the names given under `root` off the main thread, since it reads a file; the rows
    /// show them, and the device sheet offers Rename…, once they are read.
    fn load_given_names(&mut self, root: String, cx: &mut Context<Self>) {
        let loading = cx
            .background_executor()
            .spawn(async move { GivenNames::load(root) });
        cx.spawn(async move |home, cx| {
            let names = loading.await;
            let _ = home.update(cx, |home, cx| {
                if home.given_names.is_none() {
                    home.given_names = Some(names);
                    home.sync_given_names_from_list();
                    if !home.search_text.is_empty() {
                        home.narrow(cx);
                    } else {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn sync_given_names(&mut self, rows: &[rdx_viewer_core::facade::DeviceRow]) {
        self.given_name_cache.clear();
        let Some(names) = &self.given_names else {
            return;
        };
        for row in rows {
            if let Some(given) = names.name_for(row.id.clone()) {
                self.given_name_cache.insert(row.id.clone(), given);
            }
        }
    }

    fn sync_given_names_from_list(&mut self) {
        self.given_name_cache.clear();
        let Some(names) = &self.given_names else {
            return;
        };
        for row in self.list.rows() {
            if let Some(given) = names.name_for(row.id.clone()) {
                self.given_name_cache.insert(row.id.clone(), given);
            }
        }
    }

    pub(super) fn update_given_name_cache(
        &mut self,
        row_id: &str,
        name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        match name {
            Some(name) => {
                self.given_name_cache.insert(row_id.to_owned(), name);
            }
            None => {
                self.given_name_cache.remove(row_id);
            }
        }
        if !self.search_text.is_empty() {
            self.narrow(cx);
        }
    }

    /// Reads the directory on the main thread, as its wake asks.
    fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(directory) = self.directory.clone() else {
            return;
        };
        let now = self.now();
        if let Some(slow) = self.faults.list_slow_ms().filter(|slow| now < *slow) {
            self.read_later(slow - now, cx);
            return;
        }
        let snapshot = Snapshot::of(&directory).with_faults(&self.faults);
        self.sync_given_names(&snapshot.rows);
        self.note_local_network(snapshot.read, snapshot.alert.clone(), cx);
        self.list
            .read(snapshot, &self.search_text, &self.given_name_cache, now);
        self.keep_row_focus(cx);
        self.paired_pass();
        self.should_reveal_focus = true;
        cx.notify();
    }

    /// `list-slow`: the wakes before the fault's moment are read once, at that moment.
    fn read_later(&mut self, ms: u64, cx: &mut Context<Self>) {
        if self.slow_read.is_some() {
            return;
        }
        self.slow_read = Some(cx.spawn(async move |home, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(ms))
                .await;
            let _ = home.update(cx, |home, cx| home.reload(cx));
        }));
    }

    /// Keeps focus handles for each listed row, preserving handles while a row stays listed.
    fn keep_row_focus(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<String> = self
            .list
            .shown()
            .iter()
            .flat_map(|section| section.rows.iter())
            .map(|row| row.id.clone())
            .collect();
        let mut kept = std::mem::take(&mut self.row_focus);
        self.row_focus = ids
            .into_iter()
            .map(|id| {
                let focus = kept.remove(&id).unwrap_or_else(|| RowFocus::new(cx));
                (id, focus)
            })
            .collect();
    }

    /// The row whose words or buttons hold the keyboard.
    fn row_holding_keyboard(&self, window: &Window) -> Option<&String> {
        self.row_focus
            .iter()
            .find(|(_, focus)| focus.holds(window))
            .map(|(id, _)| id)
    }

    /// Moves keyboard focus to the first visible computer row (e.g. Down arrow from search).
    fn focus_first_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let first = self
            .list
            .shown()
            .iter()
            .flat_map(|section| section.rows.iter())
            .next()
            .map(|row| row.id.clone());
        if let Some(id) = first {
            self.focus_row(&id, window, cx);
            self.follow_keyboard(cx);
        }
    }

    /// Moves keyboard focus one visible computer row up (-1) or down (+1).
    fn step_row_focus(
        &mut self,
        current_id: &str,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids: Vec<&str> = self
            .list
            .shown()
            .iter()
            .flat_map(|section| section.rows.iter())
            .map(|row| row.id.as_str())
            .collect();
        let Some(pos) = ids.iter().position(|id| *id == current_id) else {
            return;
        };
        let next = pos as isize + delta;
        if next < 0 {
            window.focus(&self.search.focus_handle(cx), cx);
            return;
        }
        if let Some(target) = ids.get(next as usize) {
            let target = (*target).to_owned();
            self.focus_row(&target, window, cx);
            self.follow_keyboard(cx);
        }
    }

    /// Clears the Computers search field and focuses it.
    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_text.clear();
        self.search
            .update(cx, |search, cx| search.set_value("", window, cx));
        self.narrow(cx);
        window.focus(&self.search.focus_handle(cx), cx);
    }

    /// Shows every currently hidden device group.
    fn show_all_groups(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(directory) = &self.directory {
            for hidden in directory.hidden_groups() {
                directory.set_group_hidden(hidden.group, false);
            }
        }
        window.focus(&self.search.focus_handle(cx), cx);
        cx.notify();
    }

    /// Activates a computer row on Enter or double-click (Connect or Pair).
    fn activate_row(&mut self, row_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.row_now(row_id) else {
            return;
        };
        match action_for(&row) {
            rdx_app_chrome::home::RowAction::Connect(_) => self.connect(row_id, cx),
            rdx_app_chrome::home::RowAction::Pair => self.pair(row_id, window, cx),
            rdx_app_chrome::home::RowAction::ShowRefusal(_)
            | rdx_app_chrome::home::RowAction::None => {}
        }
    }

    /// Cancels an active join on `row_id` and returns focus to the row.
    fn cancel_join(&mut self, row_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(attempt) = self.connects.cancel(row_id) {
            self.connector.cancel(row_id, attempt);
            self.focus_row(row_id, window, cx);
            self.follow_keyboard(cx);
        }
    }

    fn on_search(
        &mut self,
        search: &Entity<InputState>,
        event: &InputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let InputEvent::Change = event {
            // Typing in the field a pairing's end gave the keyboard to: the saved row awaited
            // does not take it away mid-word.
            self.paired_focus = None;
            self.paired_settle = None;
            self.search_text = search.read(cx).value().to_string();
            self.narrow(cx);
        }
    }

    /// The search changed: the directory's rows are narrowed again by it. No pass answered, so
    /// the list's wait goes on as it was.
    fn narrow(&mut self, cx: &mut Context<Self>) {
        self.list.narrow(&self.search_text, &self.given_name_cache);
        self.keep_row_focus(cx);
        cx.notify();
    }

    /// What a snapshot says of macOS's Local Network answer: the Computers page's banner keeps
    /// it, and the hub's Welcome (its Network step on a Mac) is told with the read.
    fn note_local_network(
        &mut self,
        read: ListRead,
        alert: Option<LocalNetworkAlert>,
        cx: &mut Context<Self>,
    ) {
        let access = alert.as_ref().map(|alert| alert.access);
        self.local_network = alert;
        self.hub
            .update(cx, |hub, cx| hub.local_network(read, access, cx));
    }

    /// The look changed, or the window just opened: the window takes its rem size and
    /// backdrop, and the search field its colours, from the resolver.
    fn apply_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        appearance::apply(window, cx);
        let resolved = cx.global::<Appearance>().resolved(window);
        let colour = |token: &str| appearance::colour(resolved.colour(token));
        // The look's selected fill, which forced colours make Highlight. The field paints it
        // under the glyphs, whole. `InputEditorStyle` has no ink for selected text, so the
        // words stay `fg/primary` rather than `fg/on-selected`.
        let style = InputEditorStyle {
            foreground: colour("fg/primary"),
            muted_foreground: colour("fg/muted"),
            background: colour("bg/raised"),
            border: colour("border/strong"),
            selection: colour("bg/selected"),
            caret: colour("fg/primary"),
            ..InputEditorStyle::default()
        };
        self.search.update(cx, |search, cx| {
            search.set_editor_style(style.clone());
            cx.notify();
        });
        self.fields.restyle(&resolved, cx);
        self.device_sheet.restyle(&style, cx);
        self.welcome_at_launch(window, cx);
        cx.notify();
    }

    /// Retry on the list: rows that are up stay while it reads again, a list with no rows
    /// waits again, and a directory that never started starts. The Retry button goes with
    /// the face it stood in, so the keyboard goes to the search field.
    fn retry_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reread_list(window, cx);
        window.focus(&self.search.focus_handle(cx), cx);
        cx.notify();
    }

    /// Asks for the list again: what Retry and Refresh both do before they move the keyboard.
    fn reread_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.list.retry(self.now()) {
            ListRetry::Restart => self.start_directory(window, cx),
            ListRetry::Keep | ListRetry::Cold => {
                if let Some(directory) = &self.directory {
                    directory.refresh();
                }
            }
        }
    }

    /// Connect: a join of the row's whole screen. The keyboard stays on the Connect that was
    /// pressed: while the row connects the button is busy, not disabled, so it keeps it. The
    /// list still scrolls to show the row whole with its new line.
    fn connect(&mut self, row_id: &str, cx: &mut Context<Self>) {
        if self.begin_join(row_id, None, cx) {
            self.follow_keyboard(cx);
        }
    }

    /// The Retry on a row's failure line: a join of what the attempt it retries asked for, one
    /// application's window or the whole screen.
    fn retry_join(&mut self, row_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let app = self.connects.retry_app(row_id);
        self.join(row_id, app, window, cx);
    }

    /// A join of the row, of `app`'s window alone where it names one, for the Retry of a failure
    /// line and a device sheet's app stream, whose controls go or close with the press: the
    /// keyboard goes to the row itself.
    ///
    /// The join's hold on the directory is taken before the row is read (binding design D-2),
    /// and the row is read from the directory then, not from what the list last drew. A row
    /// that is gone or can no longer be joined shows why on its line, and the hold is let go.
    ///
    /// The row is scrolled to show whole with its new line, once that line has its place.
    fn join(
        &mut self,
        row_id: &str,
        app: Option<AppId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.begin_join(row_id, app, cx) {
            self.focus_row(row_id, window, cx);
            self.follow_keyboard(cx);
        }
    }

    /// Takes the join's hold, reads the row from the directory and starts the join, or shows
    /// why the row cannot be joined on its line; false where there is no directory to read. It
    /// moves no keyboard focus.
    fn begin_join(&mut self, row_id: &str, app: Option<AppId>, cx: &mut Context<Self>) -> bool {
        let Some(directory) = self.directory.clone() else {
            return false;
        };
        let hold = directory.hold_for_join();
        let rows = directory.rows(String::new());
        let action = rows.iter().find(|row| row.id == row_id).map(action_for);
        match to_join(action.as_ref()) {
            Ok(target) => {
                if let Some(request) = self.connects.start(row_id, target, app, Some(hold)) {
                    self.connector.connect(request, cx);
                }
            }
            Err(failed) => self.connects.refuse(row_id, failed, app),
        }
        true
    }

    /// Has the list scroll to show the row that holds the keyboard whole, with its new line.
    fn follow_keyboard(&mut self, cx: &mut Context<Self>) {
        self.is_following_keyboard = true;
        self.should_reveal_focus = true;
        cx.notify();
    }

    /// An app of a device sheet's browser: a join of the row that shows `app`'s window alone, as
    /// Connect joins its screen, and the row says how it goes as for Connect. `app` is an
    /// identifier the host listed or `typed_identifier` accepted; one the bridge would not take
    /// fails at the row and sends nothing. Under `apps-standin`, whose apps are made up, the
    /// join is refused at the row unless `connect-spawn` or `connect-bridge` keeps it from
    /// every host.
    fn stream_app(
        &mut self,
        row_id: &str,
        app: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let refused = |sentence: &str| ConnectState::failed(sentence, false);
        let Ok(app) = AppId::try_from(app) else {
            self.connects
                .refuse(row_id, refused(interface::JOIN_FAILED), None);
            self.focus_row(row_id, window, cx);
            cx.notify();
            return;
        };
        let is_kept_from_hosts = self.faults.is_connect_spawn() || self.faults.is_connect_bridge();
        if self.faults.apps_standin().is_some() && !is_kept_from_hosts {
            self.connects
                .refuse(row_id, refused(interface::STAND_IN_REFUSED), Some(app));
            self.focus_row(row_id, window, cx);
            cx.notify();
            return;
        }
        self.join(row_id, Some(app), window, cx);
    }

    pub(super) fn run_failure_action(
        &mut self,
        row_id: &str,
        action: rdx_app_chrome::connect::FailureAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use rdx_app_chrome::connect::FailureAction;
        use rdx_app_chrome::hub::{Act, Mark};
        use rdx_viewer_core::facade::Target;
        match action {
            FailureAction::OpenTailscaleAcls => {
                cx.open_url(rdx_words::TAILSCALE_ACLS_URL);
            }
            FailureAction::CopyJsonGrant => {
                self.hub.update(cx, |hub, cx| {
                    hub.act(Page::Devices, Act::CopyAccessSnippet, "", "", window, cx);
                });
            }
            FailureAction::ClearSavedKey => {
                let Some(row) = self.row_now(row_id) else {
                    self.tell_line(interface::ROW_GONE, Mark::Failure, cx);
                    return;
                };
                let Some(Target::Tailscale { device }) = row.target else {
                    return;
                };
                let row_id = row_id.to_owned();
                let (tx, rx) = async_channel::bounded(1);
                let spawned = std::thread::Builder::new()
                    .name("rdx-interface-forget-key".into())
                    .spawn(move || {
                        let mut out = Vec::new();
                        let res = rdx_ops::host_keys::run(&device, &mut out);
                        let _ = tx.try_send(res);
                    });
                if spawned.is_err() {
                    self.tell_line(interface::HELPER_FAILED, Mark::Failure, cx);
                    return;
                }
                cx.spawn_in(window, async move |home, cx| {
                    let result = rx
                        .recv()
                        .await
                        .unwrap_or(Err(interface::HELPER_FAILED.to_owned()));
                    let _ = home.update_in(cx, |home, window, cx| match result {
                        Ok(()) => {
                            home.dismiss(&row_id, window, cx);
                            home.tell_line(
                                "Cleared the saved host key. Try connecting again.",
                                Mark::Ok,
                                cx,
                            );
                        }
                        Err(_) => {
                            home.tell_line(
                                "Could not clear the saved host key.",
                                Mark::Failure,
                                cx,
                            );
                        }
                    });
                })
                .detach();
            }
        }
    }

    /// Dismiss on a row's failure line: the line goes, and the keyboard goes to the row, which is
    /// scrolled to show whole once the line has gone.
    fn dismiss(&mut self, row_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.connects.dismiss(row_id);
        self.focus_row(row_id, window, cx);
        self.is_following_keyboard = true;
        self.should_reveal_focus = true;
        cx.notify();
    }

    /// Shows `page` and puts the keyboard on its tab. This is the one way a page is shown: the
    /// sidebar's tabs, the macOS Settings menu item and the hub's [`crate::hub::HubEvent::ShowPage`]
    /// come here. A page the window cannot show yet is left alone, and so is everything while a
    /// sheet or the Welcome covers the window (the hub's ShowPage closes the Welcome first).
    pub fn show_page(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if !pages::is_reachable(page) || self.is_covered() {
            return;
        }
        // The runner hears nothing new for the page it has, so Settings' tab or Cmd-, pressed
        // while Settings shows takes Restart Hosting's arm away here, as any other page would.
        if page == Page::Settings && self.page == Page::Settings {
            self.settings
                .update(cx, |settings, cx| settings.disarm(window, cx));
        }
        if page == Page::GuestLinks && self.page == Page::GuestLinks {
            self.guest_links
                .update(cx, |guest_links, cx| guest_links.disarm(window, cx));
        }
        // The viewer's settings are read again each time the page is shown.
        if page == Page::Settings && self.page != Page::Settings {
            self.settings.update(cx, |settings, cx| settings.shown(cx));
        }
        if page == self.page {
            self.disarm_page(window, cx);
        } else {
            self.told.clear();
            if page == Page::ThisPc {
                self.this_pc.shown();
            }
        }
        self.page = page;
        self.show_on_screen(cx);
        if let Some(tab) = self.tab_focus_of(page) {
            window.focus(&tab, cx);
        }
        cx.notify();
    }

    /// Tells the runner that the window's page is on screen: what a sheet or the Welcome told
    /// it while it covered the window ends. The runner does nothing for the page it has.
    fn show_on_screen(&self, cx: &mut Context<Self>) {
        let page = self.page;
        self.hub.update(cx, |hub, cx| hub.show(Some(page), cx));
    }

    /// The Cancel of the arm that stands on the window's page (This PC, or Computers' host
    /// block), sent; nothing is sent where none stands. Settings and Guest Links take their own
    /// arms away.
    fn disarm_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.page == Page::ThisPc {
            self.disarm_this_pc(window, cx);
        }
    }

    /// The look changed (a choice, the text size, the system's own settings): whatever it
    /// moved, a second press may now stand under a pointer that stayed, so the arm that stands on
    /// the Welcome, the device sheet or the window's page goes first.
    fn disarm_on_look_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.welcome.is_open {
            self.disarm_welcome(window, cx);
        }
        self.cancel_sheet_arm(window, cx);
        self.disarm_page(window, cx);
    }

    /// The focus handle of `page`'s tab, if it has one.
    fn tab_focus_of(&self, page: Page) -> Option<FocusHandle> {
        pages::tab_of(page).and_then(|index| self.tab_focus.get(index).cloned())
    }

    /// Where the keyboard goes on the page shown when nothing on it is to have it: the search
    /// field on Computers, the selected tab on any other page, where the search field is not
    /// on screen.
    fn page_focus(&self, cx: &App) -> FocusHandle {
        match pages::recovery(self.page, false) {
            Recovery::Tab => self.tab_focus_of(self.page),
            Recovery::Row | Recovery::Search => None,
        }
        .unwrap_or_else(|| self.search.focus_handle(cx))
    }

    /// Nothing in the window holds the keyboard any more, though the person pressed nothing
    /// to move it: what held it went with the picture (the Retry of a wait that ended, a row
    /// that left the list, a join line's button the join's news replaced). An open sheet or the
    /// Welcome keeps it by its own rule. Else, on the Computers page the row it was in takes it
    /// when that row is still listed, else the search field; on any other page, where the
    /// search field is not on screen, the selected tab does.
    fn recover_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // An open sheet keeps the keyboard: what lost it was the sheet's (a button the next
        // state replaced), and nothing under the sheet may take it.
        if self.pairings.is_open() {
            window.focus(&self.code_focus, cx);
            return;
        }
        if self.code_cover.state.is_open() {
            self.recover_in_code_sheet(window, cx);
            return;
        }
        if self.list_controls.is_open() {
            self.recover_in_groups_sheet(window, cx);
            return;
        }
        if self.device_sheet.is_open() {
            self.recover_in_device_sheet(window, cx);
            return;
        }
        if self.welcome.is_open {
            self.recover_in_welcome(window, cx);
            return;
        }
        // The page's renderer first: the block now at the lost control's place.
        let is_recovered = match self.page {
            Page::Account => self.recover_in_account(window, cx),
            Page::ThisPc => self.recover_in_this_pc(window, cx),
            _ => false,
        };
        if is_recovered {
            return;
        }
        let row = window.focus_lost_restore_target(cx).filter(|target| {
            self.row_focus
                .values()
                .any(|focus| &focus.lead == target || &focus.more == target)
        });
        let to = match (pages::recovery(self.page, row.is_some()), row) {
            (Recovery::Row, Some(row)) => row,
            _ => self.page_focus(cx),
        };
        window.focus(&to, cx);
    }

    /// What the told line draws now. A sentence drawn for the first time shrinks the page's
    /// scroll viewport, so the control that holds the keyboard is scrolled back into view on
    /// the next frame, where the sentence is also given to the accessibility tree.
    fn told_drawing(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<told::Drawing> {
        let is_under_sheet = self.pairings.is_open()
            || self.code_cover.state.is_open()
            || self.list_controls.is_open()
            || self.device_sheet.is_open();
        let at = live::Keyboard::moment(window, cx);
        let drawing = self.told.draw(is_under_sheet, at)?;
        if let Some(left) = drawing.wake {
            live::wake(&live::Speak::Later(left), at, window, cx);
        }
        if drawing.is_new {
            cx.on_next_frame(window, |home, window, cx| {
                home.reveal_focused_on_page(window, cx);
                cx.notify();
            });
        }
        Some(drawing)
    }

    /// Whether a sheet or the Welcome covers the window: nothing else opens over it.
    fn is_covered(&self) -> bool {
        self.pairings.is_open()
            || self.code_cover.state.is_open()
            || self.list_controls.is_open()
            || self.device_sheet.is_open()
            || self.welcome.is_open
    }

    fn focus_row(&self, row_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(focus) = self.row_focus.get(row_id) {
            window.focus(&focus.lead, cx);
        }
    }

    /// Moves keyboard focus one stop on, then scrolls the list so a row that took it shows
    /// whole: GPUI scrolls nothing to follow focus by itself.
    fn advance_focus(&mut self, is_forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        // The sheet's own bindings take Tab while it holds the keyboard; this is Tab from
        // anywhere else while it is open, which goes into the sheet.
        if self.pairings.is_open() {
            self.modal.advance(is_forward, &self.code_focus, window, cx);
            return;
        }
        if self.code_cover.state.is_open() {
            self.advance_in_code_sheet(is_forward, window, cx);
            return;
        }
        if self.list_controls.is_open() {
            self.advance_in_groups_sheet(is_forward, window, cx);
            return;
        }
        if self.device_sheet.is_open() {
            self.advance_in_device_sheet(is_forward, window, cx);
            return;
        }
        if self.welcome.is_open {
            self.advance_in_welcome(is_forward, window, cx);
            return;
        }
        if is_forward {
            window.focus_next(cx);
        } else {
            window.focus_prev(cx);
        }
        self.is_following_keyboard = true;
        self.reveal_focused_on_page(window, cx);
    }

    /// Scrolls whatever the page on screen scrolls so the control that holds the keyboard shows.
    fn reveal_focused_on_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reveal_focused_row(window, cx);
        match self.page {
            Page::Settings => self
                .settings
                .update(cx, |settings, cx| settings.reveal_focused(window, cx)),
            Page::GuestLinks => self
                .guest_links
                .update(cx, |guest_links, cx| guest_links.reveal_focused(window, cx)),
            Page::Account => self.reveal_in_account(window, cx),
            Page::ThisPc => self.reveal_in_this_pc(window, cx),
            _ => {}
        }
    }

    /// The person's own scroll of the list (wheel or trackpad): the window stops moving the list
    /// until their next press or Tab move. A phase-only event with no movement is not a scroll.
    fn person_scrolled(&mut self, event: &ScrollEvent, window: &Window) {
        let delta = event.delta.pixel_delta(window.line_height());
        if delta.x != px(0.) || delta.y != px(0.) {
            self.is_following_keyboard = false;
        }
    }

    /// Scrolls the list so the row that holds the keyboard (on itself or on a control inside it)
    /// shows whole with the line under it, by the rows' places as last prepainted. Nothing moves
    /// when the list is not following the keyboard, no row holds it or the row already shows.
    fn reveal_focused_row(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.is_following_keyboard {
            return;
        }
        // The row's words, or one of its buttons (Connect, More…, a join line's Retry or Dismiss).
        let Some(id) = self.row_holding_keyboard(window) else {
            return;
        };
        let Some(row) = self.row_bounds.borrow().get(id).copied() else {
            return;
        };
        let line = self.line_bounds.borrow().get(id).map(|line| Span {
            top: f32::from(line.top()),
            bottom: f32::from(line.bottom()),
        });
        let viewport = self.list_scroll.bounds();
        let block = Span {
            top: f32::from(row.top()),
            bottom: f32::from(row.bottom()),
        };
        let view = Span {
            top: f32::from(viewport.top()),
            bottom: f32::from(viewport.bottom()),
        };
        let Some(shift) = shift_to_show_row(block, line, view) else {
            return;
        };
        let offset = self.list_scroll.offset();
        self.list_scroll
            .set_offset(gpui::point(offset.x, offset.y + px(shift)));
        cx.notify();
    }

    /// Asks for a redraw when the list's picture next changes (and every skeleton frame while
    /// the bars pulse), with a timer rather than a busy loop. An earlier timer that is still to
    /// come is kept.
    fn schedule_wake(&mut self, now: u64, in_ms: Option<u64>, cx: &mut Context<Self>) {
        let Some(in_ms) = in_ms else {
            return;
        };
        let due = now.saturating_add(in_ms);
        if matches!(&self.wake, Some((at, _)) if *at > now && *at <= due) {
            return;
        }
        let task = cx.spawn(async move |home, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(in_ms))
                .await;
            let _ = home.update(cx, |_, cx| cx.notify());
        });
        self.wake = Some((due, task));
    }
}

impl Render for Home {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Refilled by this frame's prepaint, so a line that went leaves no stale place.
        self.line_bounds.borrow_mut().clear();
        // A move of the keyboard by the person or the app draws the window again, and this view
        // draws first: the window's record of the last move is right to a drawing.
        live::Keyboard::observe(window, cx);
        let appearance = cx.global::<Appearance>();
        let resolved = appearance.resolved(window);
        let faces = appearance.faces();
        // The layout follows the window's width in rem, so a larger text size narrows it too.
        // Measured inside the window's own frame where one is drawn (`crate::frame`).
        let is_narrow =
            layout::is_narrow(frame::content_width(window), f32::from(window.rem_size()));
        let animates = resolved.animates();
        let now = self.now();
        let load = self.list.load();
        load.set_animations(animates);
        let face = load.face(now);
        // The bars are drawn only on the skeleton's face (`ListView::Loading`), so only there
        // does their pulse ask for a frame each tick: elsewhere such frames would change nothing.
        let pulses = animates && face == Face::Skeleton && load.pulses(now);
        let pulse_ms = self.pulse.elapsed(now, pulses);
        let skeleton_opacity = load.skeleton_opacity(now, pulse_ms);
        if let Some(words) = load.take_announcement(now) {
            self.announced.give(words);
        }
        let wake_in = load.wake_in(now);
        let wake_in = if pulses {
            Some(wake_in.map_or(skeleton::FRAME_MS, |ms| ms.min(skeleton::FRAME_MS)))
        } else {
            wake_in
        };
        self.schedule_wake(now, wake_in, cx);
        if std::mem::take(&mut self.should_reveal_focus) {
            // A pass may have put rows above the focused one (the local network's section
            // arrives later than Tailscale's); its new place is known after this frame.
            cx.on_next_frame(window, |home, window, cx| {
                home.settle_paired_focus(window, cx);
                home.reveal_focused_row(window, cx)
            });
        }
        let view = list_view(face, self.list.shown(), &self.search_text);
        let paint = paint::Paint::new(
            resolved,
            faces,
            is_narrow,
            window.focused(cx),
            window.last_input_was_keyboard(),
        );
        // A cover is drawn by this window's own state, which a drawing changes (the renderer's
        // focus handles, what the code sheet says): it is made before the window is painted.
        // The pairing sheet's field name holds still while the field has the keyboard.
        let is_code_focused = self.code_focus.is_focused(window);
        self.pairings.note_focus(is_code_focused);
        let told = self.told_drawing(window, cx);
        let cover = match self.code_sheet_element(&paint, window, cx) {
            Some(sheet) => Some(sheet),
            None => match self.groups_sheet_element(&paint, cx) {
                Some(sheet) => Some(sheet),
                None => match self.device_sheet_element(&paint, window, cx) {
                    Some(sheet) => Some(sheet),
                    None => self.welcome_element(&paint, told.as_ref(), window, cx),
                },
            },
        };
        // Account is not drawn under a sheet or the Welcome: the Welcome draws its sign-in
        // fields, and a field keeps one place and layout per frame, so it must be painted once.
        let is_covered = self.is_covered();
        let account = (self.page == Page::Account && !is_covered)
            .then(|| self.account_element(&paint, is_narrow, window, cx));
        // This PC is drawn under a cover too, as the Computers page is: no cover draws its
        // fields (the code sheet takes the pairing section, the Welcome's host step the hosting
        // card, the sign-in switch and the permissions), and its nodes stay in the tree, hidden,
        // so its live words are not said again as the cover closes (#738).
        let this_pc = (self.page == Page::ThisPc)
            .then(|| self.this_pc_element(&paint, is_narrow, window, cx));
        let told = told.filter(|_| !self.welcome.is_open).map(|drawing| {
            let dismiss = crate::kit::press(cx, |home: &mut Home, _, cx| {
                home.told.clear();
                cx.notify();
            });
            told::paint::line(&paint, &drawing, Place::Pane { is_narrow }, Some(dismiss))
        });
        let update_card = self.update_card_element(&paint, is_narrow, window, cx);
        // The region draws what the window's content does not hide: its words follow the same
        // condition that hides the content under a sheet (`Paint::home`).
        let is_under_sheet = self.pairings.is_open() || cover.is_some();
        let announcement = self
            .announced
            .draw(is_under_sheet)
            .map(|words| SharedString::from(words.to_owned()));
        // After every cover and block above moved the keyboard as it does in this drawing.
        self.judge_told_lines(&view, window, cx);
        let drawn = paint::Drawn {
            account,
            this_pc,
            cover,
            update_card,
            told,
            announcement,
        };
        let home = paint.home(self, view, skeleton_opacity, drawn, window, cx);
        frame::framed(&paint, home, window, cx)
    }
}
