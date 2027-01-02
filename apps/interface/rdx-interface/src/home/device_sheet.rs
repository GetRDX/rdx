//! The device sheet a row's More… opens ([`crate::device_sheet`] decides what it offers and what
//! a press comes to): its actions, the host's apps to stream one, a name given on this computer
//! and the row's addresses, over the shared modal sheet ([`crate::sheet`]) as Show Groups… is.
//! Every press reads the row from the directory again, as Connect does; a row that went closes
//! the sheet and says so on the told line. The host is asked for its apps and a name is saved
//! on a thread of their own, never on the main thread.
//!
//! The Actions view's Update Its RDX… and Reset Quality Settings… are the hub's blocks for the
//! row as the directory has it at each drawing (`Hub::device_blocks`), drawn by the shared
//! renderer ([`crate::blocks`]) with its own state for the sheet, so its armed block and its
//! focus rules are This PC's: the keyboard goes to Cancel as the arm appears, back to the first
//! press as it goes (else to Close), and leaving it while it stands sends its Cancel. Close,
//! Escape, any other action of the sheet and a look change send that Cancel too, whether or not
//! the arm is drawn at that moment, and so does a wake of the directory after which the row no
//! longer draws it; a wake that finds the row gone closes the sheet. The second press closes the
//! sheet and gives the keyboard back to the row's More…; the hub says its answer on the told
//! line. An arm whose window runs out while the sheet is open is said on the sheet's own line,
//! under its view, in the ambient class, once the keyboard has settled after the armed block went
//! (issue 710). One name save runs at a time in a window: each rewrites the whole file.

use super::Home;
use crate::a11y::mark_ambient;
use crate::appearance::rem;
use crate::blocks::{Blocks, BlocksNow, OnAct, Surface};
use crate::device_sheet::{
    Action, DeviceSheet, Follow, NameSaved, Offers, RenameDone, STREAMS_ONE_APP, View, actions,
    address_lines, closes_sheet, follows, is_apps_locked, rename_done,
};
use crate::kit::{Kit, Press, Voice, press, size};
use crate::live::{self, Keyboard};
use crate::sheet::{self, Modal, Parts};
use crate::told::PageLine;
use gpui::{
    AnyElement, App, AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable,
    InteractiveElement, IntoElement, ParentElement, Role, SharedString, StatefulInteractiveElement,
    Styled, Subscription, Task, Window, div, prelude::FluentBuilder,
};
use gpui_base::input::{InputAccessibility, InputEditorStyle, InputEvent, InputState};
use rdx_app_chrome::device_sheet::{AppLine, AppsSheet, RenameSheet};
use rdx_app_chrome::hub::{Act, Block, Mark, Page};
use rdx_control::app_bridge::PremiumFeature;
use rdx_viewer_core::facade::{
    DeviceRow, GivenNames, HostAppList, Target, device_names_not_saved, host_apps,
};
use rdx_words::{app, app_shell, interface, stream};
use std::rc::Rc;
use std::sync::Arc;

/// The widest a field of the sheet grows.
const FIELD_WIDTH: u16 = 384;

/// What the sheet keeps while the window lives.
pub(super) struct DeviceSheetUi {
    state: DeviceSheet,
    modal: Modal,
    /// Close, or Cancel in the Rename view: what takes the keyboard where nothing else can.
    close: FocusHandle,
    /// The first action of the Actions view, or the first Copy of the Addresses view: what the
    /// keyboard lands on as the view first draws.
    lead: FocusHandle,
    apps_search: Entity<InputState>,
    name_field: Entity<InputState>,
    /// The ask for the host's apps under way, for the Apps view that made it.
    asking: Option<Task<()>>,
    /// A name save is under way, from the Rename view or the Actions view's Reset Name: each
    /// reads and writes the whole file, so the window starts no other until it ends.
    is_saving_name: bool,
    /// The renderer of the Actions view's asked-twice acts, new for each opening, and the hook
    /// that closes the sheet on their second press and the reading of the blocks it draws,
    /// kept to make the next one with.
    blocks: Blocks,
    on_act: OnAct,
    blocks_now: BlocksNow,
    /// The sheet's own line: what the hub told while the sheet is open that the window's line,
    /// under the sheet, would hold back until it closes, which is only an arm that ran out
    /// (`crate::told::route`). It goes with the next press and as the sheet opens or closes.
    pub(super) told: PageLine,
    _subscriptions: Vec<Subscription>,
}

impl DeviceSheetUi {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Home>) -> Self {
        let apps_search = cx.new(|cx| {
            let mut search = InputState::new(window, cx).placeholder(app_shell::APPS_SEARCH);
            search.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some(app_shell::APPS_SEARCH.into()))
                    .with_placeholder(Some(app_shell::APPS_SEARCH.into())),
            );
            search
        });
        let name_field = cx.new(|cx| InputState::new(window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&apps_search, window, Home::on_apps_search),
            cx.subscribe_in(
                &name_field,
                window,
                |home, _, event, window, cx| match event {
                    InputEvent::PressEnter { .. } => home.rename_done_pressed(window, cx),
                    // Done waits while the field is empty.
                    InputEvent::Change => cx.notify(),
                    InputEvent::Focus | InputEvent::Blur => {}
                },
            ),
        ];
        // The second press closes the sheet before the hub hears of it, so nothing sends the
        // Cancel of the arm it fires.
        let on_act: OnAct = Rc::new(cx.listener(|home: &mut Home, act: &Act, window, cx| {
            if closes_sheet(act) {
                home.shut_device_sheet(window, cx);
            }
        }));
        // The renderer judges whether the arm the keyboard left still stands by the sheet's own
        // blocks: the runner's for Computers are its host block, which never holds a row's arm.
        let home = cx.weak_entity();
        let blocks_now: BlocksNow = Rc::new(move |cx: &App| {
            home.upgrade()
                .map_or_else(Vec::new, |home| home.read(cx).sheet_blocks(cx))
        });
        Self {
            state: DeviceSheet::default(),
            modal: Modal::new(cx),
            close: cx.focus_handle().tab_stop(true),
            lead: cx.focus_handle().tab_stop(true),
            apps_search,
            name_field,
            asking: None,
            is_saving_name: false,
            blocks: sheet_renderer(&on_act, &blocks_now, cx),
            on_act,
            blocks_now,
            told: PageLine::default(),
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.state.is_open()
    }

    /// The look changed: both fields take their colours from the resolver again.
    pub(super) fn restyle(&self, style: &InputEditorStyle, cx: &mut Context<Home>) {
        for field in [&self.apps_search, &self.name_field] {
            let style = style.clone();
            field.update(cx, |field, cx| {
                field.set_editor_style(style);
                cx.notify();
            });
        }
    }
}

impl Home {
    /// What changes what the sheet offers for `row` beside the row itself.
    pub(super) fn offers(&self, row: &DeviceRow) -> Offers {
        self.offers_with(self.given_name_of(row).is_some())
    }

    pub(super) fn offers_with(&self, has_given_name: bool) -> Offers {
        Offers {
            streams_one_app: STREAMS_ONE_APP,
            has_names: self.given_names.is_some(),
            has_given_name,
        }
    }

    fn given_name_of(&self, row: &DeviceRow) -> Option<String> {
        self.given_names
            .as_ref()
            .and_then(|names| names.name_for(row.id.clone()))
    }

    /// The row as the directory has it now.
    pub(super) fn row_now(&self, row_id: &str) -> Option<DeviceRow> {
        let directory = self.directory.as_ref()?;
        directory
            .rows(String::new())
            .into_iter()
            .find(|row| row.id == row_id)
    }

    /// Opens the device sheet directly on the Apps view for `row_id` (or Account if locked).
    pub(super) fn open_device_apps(
        &mut self,
        row_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_covered() {
            return;
        }
        let Some(row) = self.row_now(row_id) else {
            return;
        };
        if !actions(&row, self.offers(&row)).contains(&Action::Apps) {
            return;
        }
        if self.is_apps_locked(cx) {
            self.show_page(Page::Account, window, cx);
            return;
        }
        self.device_sheet.state.open(row.clone());
        self.device_sheet.told.clear();
        self.open_apps(row, window, cx);
    }

    /// Returns from a subview (Apps, Rename, Addresses) to the device's Actions view.
    fn back_to_device_actions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.device_sheet.state.is_saving_rename() {
            return;
        }
        let Some(row) = self.sheet_row_now(window, cx) else {
            return;
        };
        self.device_sheet.asking = None;
        self.device_sheet.state.show(row, View::Actions);
        self.focus_lead_next_frame(window, cx);
        cx.notify();
    }

    /// More…: the sheet opens on the row's actions, as the directory has the row now. Nothing
    /// opens over another sheet or the Welcome, or for a row that went or offers nothing. The
    /// first action takes the keyboard on the frame after the one that first draws the sheet.
    pub(super) fn open_device_sheet(
        &mut self,
        row_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_covered() {
            return;
        }
        let Some(row) = self.row_now(row_id) else {
            return;
        };
        if actions(&row, self.offers(&row)).is_empty() {
            return;
        }
        self.device_sheet.state.open(row);
        self.device_sheet.told.clear();
        self.focus_lead_next_frame(window, cx);
        cx.notify();
    }

    /// The sheet's row as the directory has it at a press. A row that went closes the sheet,
    /// says so on the told line and gives the keyboard to the search field.
    fn sheet_row_now(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<DeviceRow> {
        let row_id = self.device_sheet.state.opened()?.row.id.clone();
        let row = self.row_now(&row_id);
        if row.is_none() {
            self.close_for_row_gone(window, cx);
        }
        row
    }

    /// The sheet's row went: the arm that stands in the sheet is cancelled, the sheet closes,
    /// the keyboard goes to the search field and the told line says so. It says so on the next
    /// frame, after the runner's word of the Cancel (`HubEvent::Pressed`) has cleared the line.
    fn close_for_row_gone(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_sheet_arm(window, cx);
        if self.device_sheet.state.close().is_none() {
            return;
        }
        self.sheet_closed(cx);
        window.focus(&self.search.focus_handle(cx), cx);
        cx.on_next_frame(window, |home, _, cx| {
            home.told.tell(interface::ROW_GONE.to_owned(), false);
            cx.notify();
        });
    }

    /// A wake of the directory while the sheet is open: a row that went closes it and says so,
    /// and an arm of the row's acts that the row as the directory has it now no longer draws
    /// (its machine has nothing to join any more, or another took the row) is cancelled.
    pub(super) fn follow_directory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(opened) = self.device_sheet.state.opened() else {
            return;
        };
        let blocks = self
            .row_now(&opened.row.id)
            .map(|row| self.blocks_for(&row, cx));
        let is_standing = self.hub.read(cx).hub_now().is_device_arm_standing();
        match follows(blocks.as_deref(), is_standing) {
            Follow::Stays => {}
            Follow::Disarms => self.cancel_sheet_arm(window, cx),
            Follow::Closes => self.close_for_row_gone(window, cx),
        }
    }

    /// Close, Cancel or Escape: ignored while a Rename save is in flight (so Escape cannot
    /// dismiss the sheet mid-write); otherwise the arm that stands in the sheet is cancelled, the
    /// sheet closes and the keyboard goes back to the row's More….
    pub(super) fn close_device_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.device_sheet.state.is_saving_rename() {
            return;
        }
        self.cancel_sheet_arm(window, cx);
        self.shut_device_sheet(window, cx);
    }

    /// The sheet closes, sending nothing, and the keyboard goes back to the row's More….
    fn shut_device_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.device_sheet.state.close() else {
            return;
        };
        self.sheet_closed(cx);
        self.focus_more(&row.id, window, cx);
    }

    /// The sheet has closed, however it did: the ask for apps goes, and so does the renderer's
    /// arm and focus, which the next opening makes new.
    fn sheet_closed(&mut self, cx: &mut Context<Self>) {
        self.device_sheet.asking = None;
        self.device_sheet.told.clear();
        self.renew_sheet_blocks(cx);
        cx.notify();
    }

    /// A new renderer for the next opening: what this one kept of its arm and focus goes now.
    fn renew_sheet_blocks(&mut self, cx: &mut Context<Self>) {
        let ui = &self.device_sheet;
        let blocks = sheet_renderer(&ui.on_act, &ui.blocks_now, cx);
        self.device_sheet.blocks = blocks;
    }

    /// The hub's asked-twice blocks for the sheet's row as the directory has it now, shown by
    /// the name the list shows: what the Actions view draws, so a row that went draws none.
    /// None with the sheet closed.
    fn sheet_blocks(&self, cx: &App) -> Vec<Block> {
        let row = self
            .device_sheet
            .state
            .opened()
            .and_then(|opened| self.row_now(&opened.row.id));
        row.map_or_else(Vec::new, |row| self.blocks_for(&row, cx))
    }

    fn blocks_for(&self, row: &DeviceRow, cx: &App) -> Vec<Block> {
        let shown = self.given_name_of(row).unwrap_or_else(|| row.name.clone());
        self.hub.read(cx).hub_now().device_blocks(row, &shown)
    }

    /// The Cancel of the arm of a row's acts that stands in the hub, sent whether or not the
    /// sheet draws it now (its row may have changed or gone); nothing is sent where none stands.
    /// The sheet closes or leaves its Actions view, the directory no longer draws the arm, or
    /// the look changed. Only a row's acts are cancelled: a Stop Hosting… armed on Computers'
    /// host block before More… was pressed stands under the sheet, which tells the runner of no
    /// page, and is not the sheet's.
    pub(super) fn cancel_sheet_arm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.hub.read(cx).hub_now().is_device_arm_standing() {
            return;
        }
        self.hub.update(cx, |hub, cx| {
            hub.act(Page::Devices, Act::CancelHostArm, "", "", window, cx)
        });
    }

    /// The keyboard goes to the row's More…, or to the row where it has none any more, or to
    /// the search field where the row went.
    fn focus_more(&self, row_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let to = self
            .row_focus
            .get(row_id)
            .map(|focus| focus.more.clone())
            .unwrap_or_else(|| self.search.focus_handle(cx));
        window.focus(&to, cx);
    }

    fn focus_lead_next_frame(&self, window: &mut Window, cx: &mut Context<Self>) {
        cx.on_next_frame(window, |home, window, cx| {
            let ui = &home.device_sheet;
            let to = match ui.state.opened().map(|opened| &opened.view) {
                None => return,
                Some(View::Apps(_)) => ui.apps_search.focus_handle(cx),
                Some(View::Rename(_)) => ui.name_field.focus_handle(cx),
                Some(View::Actions | View::Addresses { .. }) => ui.lead.clone(),
            };
            window.focus(&to, cx);
        });
    }

    /// One of the Actions view's buttons, for the row as the directory has it now. An action
    /// the row no longer offers does nothing.
    fn device_action(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        self.device_sheet.told.clear();
        // Every action leaves the Actions view or closes the sheet: an arm there goes first.
        self.cancel_sheet_arm(window, cx);
        let Some(row) = self.sheet_row_now(window, cx) else {
            return;
        };
        if !actions(&row, self.offers(&row)).contains(&action) {
            cx.notify();
            return;
        }
        match action {
            Action::Apps => self.open_apps(row, window, cx),
            Action::Rename => self.open_rename(row, window, cx),
            Action::ResetName => self.reset_name(row, window, cx),
            Action::CheckVersion(act) => {
                self.close_device_sheet(window, cx);
                // The answer comes back as the hub's toast, to the told line (`hub_events`).
                self.hub.update(cx, |hub, cx| {
                    hub.act(Page::Devices, act, "", "", window, cx)
                });
            }
            // The hub's renderer draws these and sends their presses itself.
            Action::AskedTwice => {}
            Action::Addresses => {
                self.device_sheet
                    .state
                    .show(row, View::Addresses { copied_index: None });
                self.focus_lead_next_frame(window, cx);
                cx.notify();
            }
        }
    }

    /// Whether the account's plan locks streaming one app, as the hub last read it.
    fn is_apps_locked(&self, cx: &Context<Self>) -> bool {
        is_apps_locked(
            self.hub
                .read(cx)
                .hub()
                .unlocks(PremiumFeature::AppStreaming),
        )
    }

    /// Apps…: where the plan locks it, the sheet closes and the Account page shows; else the
    /// app browser, which asks the host once for its apps, off the main thread.
    fn open_apps(&mut self, row: DeviceRow, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_apps_locked(cx) {
            self.close_device_sheet(window, cx);
            self.show_page(Page::Account, window, cx);
            return;
        }
        let Some(Target::Tailscale { device }) = row.target.clone() else {
            return;
        };
        self.device_sheet
            .apps_search
            .update(cx, |search, cx| search.set_value("", window, cx));
        let view = View::Apps(AppsSheet::new(row.clone()));
        let Some(generation) = self.device_sheet.state.show(row, view) else {
            return;
        };
        self.device_sheet.asking = Some(self.ask_apps(device, generation, cx));
        self.focus_lead_next_frame(window, cx);
        cx.notify();
    }

    /// Asks `device` for its apps on a thread of its own (the `apps-standin` fault answers in
    /// its place), for the Apps view numbered `generation`.
    fn ask_apps(&self, device: String, generation: u64, cx: &mut Context<Self>) -> Task<()> {
        let (answer, answered) = async_channel::bounded::<HostAppList>(1);
        match self.faults.apps_standin() {
            Some(list) => {
                let _ = answer.try_send(list);
            }
            None => {
                std::thread::spawn(move || {
                    let _ = answer.send_blocking(host_apps(device));
                });
            }
        }
        cx.spawn(async move |home, cx| {
            let Ok(list) = answered.recv().await else {
                return;
            };
            let _ = home.update(cx, |home, cx| {
                if home.device_sheet.state.listed(generation, list) {
                    cx.notify();
                }
            });
        })
    }

    fn on_apps_search(
        &mut self,
        search: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => {
                let query = search.read(cx).value().to_string();
                if let Some(View::Apps(apps)) = self.apps_view_mut() {
                    apps.query = query;
                    cx.notify();
                }
            }
            InputEvent::PressEnter { .. } => {
                let app = match self.apps_view_mut() {
                    Some(View::Apps(apps)) => apps.to_stream(true),
                    _ => None,
                };
                if let Some(app) = app {
                    self.stream_from_sheet(app, window, cx);
                }
            }
            InputEvent::Focus | InputEvent::Blur => {}
        }
    }

    fn apps_view_mut(&mut self) -> Option<&mut View> {
        self.device_sheet
            .state
            .opened_mut()
            .map(|opened| &mut opened.view)
            .filter(|view| matches!(view, View::Apps(_)))
    }

    /// An app of the browser, Stream or Return in its search: the sheet closes and the row
    /// joins that app's window alone, as Connect joins the screen.
    fn stream_from_sheet(&mut self, app: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.sheet_row_now(window, cx) else {
            return;
        };
        self.shut_device_sheet(window, cx);
        self.stream_app(&row.id, app, window, cx);
    }

    /// Rename…: the name field holds the name given, or nothing, with the machine's own name as
    /// its placeholder.
    fn open_rename(&mut self, row: DeviceRow, window: &mut Window, cx: &mut Context<Self>) {
        let given = self.given_name_of(&row);
        let own = SharedString::from(row.name.clone());
        self.device_sheet.name_field.update(cx, |field, cx| {
            field.set_accessibility(
                InputAccessibility::new(Some(Role::TextInput))
                    .with_label(Some(app_shell::RENAME.into()))
                    .with_placeholder(Some(own.clone())),
            );
            field.set_placeholder(own, window, cx);
            field.set_value(given.clone().unwrap_or_default(), window, cx);
        });
        let view = View::Rename(RenameSheet::new(row.clone(), given.is_some()));
        self.device_sheet.state.show(row, view);
        self.focus_lead_next_frame(window, cx);
        cx.notify();
    }

    /// Done, or Return in the name field.
    pub(super) fn rename_done_pressed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_renaming_idle() {
            return;
        }
        let Some(row) = self.sheet_row_now(window, cx) else {
            return;
        };
        let typed = self.device_sheet.name_field.read(cx).value().to_string();
        match rename_done(&typed, &row, self.given_name_of(&row).as_deref()) {
            RenameDone::Waits => {}
            RenameDone::Unchanged => self.close_device_sheet(window, cx),
            RenameDone::Save(name) => self.save_name(row, name, window, cx),
        }
    }

    /// Reset Name in the Rename view: the name given is cleared, and the sheet closes once it is.
    fn rename_reset_pressed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_renaming_idle() {
            return;
        }
        if let Some(row) = self.sheet_row_now(window, cx) {
            self.save_name(row, None, window, cx);
        }
    }

    /// The Rename view shows and no name save is under way, its own or the Actions view's
    /// Reset Name's.
    fn is_renaming_idle(&self) -> bool {
        !self.device_sheet.is_saving_name
            && matches!(
                self.device_sheet.state.opened().map(|opened| &opened.view),
                Some(View::Rename(rename)) if !rename.is_saving
            )
    }

    /// Saves `name` (None clears it) for the Rename view on a thread of its own; its buttons
    /// wait meanwhile and the field keeps its text. A save that went through closes the sheet
    /// and gives the keyboard to the row's More…; one that failed says why in the view.
    fn save_name(
        &mut self,
        row: DeviceRow,
        name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(names) = self.given_names.clone() else {
            return;
        };
        let Some(opened) = self.device_sheet.state.opened_mut() else {
            return;
        };
        let View::Rename(rename) = &mut opened.view else {
            return;
        };
        rename.is_saving = true;
        rename.failure = None;
        let generation = opened.generation;
        let saved_name = name.clone();
        let saved = self.set_name_off_thread(names, row.id.clone(), name);
        cx.spawn_in(window, async move |home, cx| {
            let answer = saved.recv().await;
            let _ = home.update_in(cx, |home, window, cx| {
                let failure = home.name_save_ended(answer);
                if failure.is_none() {
                    home.update_given_name_cache(&row.id, saved_name, cx);
                }
                match home.device_sheet.state.name_saved(generation, failure) {
                    NameSaved::Closed => {
                        home.sheet_closed(cx);
                        home.focus_more(&row.id, window, cx);
                    }
                    NameSaved::FailedInView => {}
                    NameSaved::Deferred(Some(sentence)) => {
                        home.told.tell(sentence, false);
                    }
                    NameSaved::Deferred(None) => {}
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Reset Name in the Actions view: the sheet closes at once, the name is cleared off the
    /// main thread, and a failure is said on the told line. It waits while another save is
    /// under way.
    fn reset_name(&mut self, row: DeviceRow, window: &mut Window, cx: &mut Context<Self>) {
        if self.device_sheet.is_saving_name {
            return;
        }
        let Some(names) = self.given_names.clone() else {
            return;
        };
        self.close_device_sheet(window, cx);
        let row_id = row.id.clone();
        let saved = self.set_name_off_thread(names, row.id, None);
        cx.spawn(async move |home, cx| {
            let answer = saved.recv().await;
            let _ = home.update(cx, |home, cx| {
                let failure = home.name_save_ended(answer);
                if let Some(sentence) = failure {
                    home.told.tell(sentence, false);
                } else {
                    home.update_given_name_cache(&row_id, None, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Gives the machine of `row_id` the name `name` (None clears it) on a thread of its own:
    /// it writes a file, and the window starts no other save until this one ends
    /// ([`Self::name_save_ended`]). What comes back is why it was not saved. The `rename-fails`
    /// fault refuses it with the core's sentence and writes nothing.
    fn set_name_off_thread(
        &mut self,
        names: Arc<GivenNames>,
        row_id: String,
        name: Option<String>,
    ) -> async_channel::Receiver<Option<String>> {
        self.device_sheet.is_saving_name = true;
        let (told, saved) = async_channel::bounded(1);
        if self.faults.is_rename_failed() {
            let _ = told.try_send(Some(device_names_not_saved()));
            return saved;
        }
        std::thread::spawn(move || {
            let failure = names.set(row_id, name).err().map(|error| error.to_string());
            let _ = told.send_blocking(failure);
        });
        saved
    }

    /// A name save ended: the next may start. Why it was not saved; a thread that ended without
    /// a word saved nothing the window can vouch for, so it says the core's sentence for that.
    fn name_save_ended(
        &mut self,
        answer: Result<Option<String>, async_channel::RecvError>,
    ) -> Option<String> {
        self.device_sheet.is_saving_name = false;
        answer.unwrap_or_else(|_| Some(device_names_not_saved()))
    }

    /// Copy beside an address: the address goes to the clipboard and marks that exact row copied.
    fn copy_address(
        &mut self,
        index: usize,
        address: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sheet_row_now(window, cx).is_none() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(address));
        if let Some(opened) = self.device_sheet.state.opened_mut()
            && let View::Addresses { copied_index } = &mut opened.view
        {
            *copied_index = Some(index);
        }
        cx.notify();
    }

    /// The sheet's Tab: only among its own controls, wrapping.
    pub(super) fn advance_in_device_sheet(
        &self,
        is_forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ui = &self.device_sheet;
        ui.modal.advance(is_forward, &ui.close, window, cx);
    }

    /// What held the keyboard in the sheet went: in the Actions view the renderer of its
    /// asked-twice acts puts it on what now stands at that place where it held it; else the
    /// field of the view that has one, else Close.
    pub(super) fn recover_in_device_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ui = &mut self.device_sheet;
        let view = ui.state.opened().map(|opened| &opened.view);
        if matches!(view, Some(View::Actions)) && ui.blocks.recover_focus(window, cx) {
            return;
        }
        let to = match view {
            Some(View::Apps(_)) => ui.apps_search.focus_handle(cx),
            Some(View::Rename(_)) => ui.name_field.focus_handle(cx),
            _ => ui.close.clone(),
        };
        window.focus(&to, cx);
    }

    /// The Actions view's asked-twice acts as they draw now, by the shared renderer, which then
    /// moves the keyboard by its arm rules with Close as its last resort. None where the hub
    /// gives the row none.
    fn asked_twice_element(
        &mut self,
        kit: &Kit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let blocks = self.sheet_blocks(cx);
        let surface = Surface {
            page: Page::Devices,
            title: None,
            blocks: &blocks,
            runner: &self.hub,
            fields: &self.fields,
            now: None,
        };
        let drawn = self.device_sheet.blocks.render(surface, kit, window, cx);
        let close = self.device_sheet.close.clone();
        self.device_sheet.blocks.keep_keyboard(&close, window, cx);
        (!blocks.is_empty()).then_some(drawn)
    }

    /// The sheet's own line, under its view, as a live line with its mark in the toast's live
    /// class; new words are said once the keyboard has settled after its last move
    /// (`crate::live`).
    fn sheet_told_line(
        &mut self,
        kit: &Kit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let at = Keyboard::moment(window, cx);
        let drawing = self.device_sheet.told.draw(at)?;
        if drawing.is_reannouncing {
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }
        live::wake(&drawing.spoken, at, window, cx);
        Some(kit.status_line(
            "device-sheet-told",
            drawing.mark,
            drawing.words.into(),
            drawing.voice,
        ))
    }

    /// The sheet as it draws now, while it is open.
    pub(super) fn device_sheet_element(
        &mut self,
        kit: &Kit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let is_actions = matches!(self.device_sheet.state.opened()?.view, View::Actions);
        let asked = is_actions
            .then(|| self.asked_twice_element(kit, window, cx))
            .flatten();
        // After the asked-twice acts moved the keyboard by their arm rules.
        let told = self.sheet_told_line(kit, window, cx);
        let window = &*window;
        let opened = self.device_sheet.state.opened()?;
        let shown = self
            .given_name_of(&opened.row)
            .unwrap_or_else(|| opened.row.name.clone());
        let on_close = press(cx, |home, window, cx| home.close_device_sheet(window, cx));
        let (title, body, actions) = match &opened.view {
            View::Actions => (
                shown,
                self.actions_body(kit, &opened.row, asked, cx),
                Vec::new(),
            ),
            View::Apps(apps) => (
                app_shell::apps_on(&shown),
                self.apps_body(kit, apps, window, cx),
                self.apps_actions(kit, apps, cx),
            ),
            View::Rename(rename) => (
                shown,
                self.rename_body(kit, rename, window, cx),
                self.rename_actions(kit, rename, cx),
            ),
            View::Addresses { copied_index } => (
                shown,
                self.addresses_body(kit, &opened.row, *copied_index, cx),
                Vec::new(),
            ),
        };
        let mut actions = actions;
        if matches!(opened.view, View::Apps(_) | View::Addresses { .. }) {
            let on_back = press(cx, |home, window, cx| {
                home.back_to_device_actions(window, cx)
            });
            actions.insert(
                0,
                kit.button(
                    "device-back",
                    app_shell::BACK.into(),
                    app_shell::BACK.into(),
                    kit.sheet_button_look(),
                    Some(on_back),
                ),
            );
        }
        if !matches!(opened.view, View::Rename(_)) {
            actions.push(kit.tracked_button(
                "device-close",
                app::CLOSE.into(),
                kit.sheet_button_look(),
                &self.device_sheet.close,
                Some(on_close.clone()),
            ));
        }
        Some(sheet::sheet(
            kit,
            &self.device_sheet.modal,
            Parts {
                id: "device-sheet",
                title: title.into(),
                body: std::iter::once(body).chain(told).collect(),
                actions,
                heading: None,
                first: self.device_sheet.close.clone(),
                on_cancel: on_close,
            },
        ))
    }

    /// The Actions view: a column of buttons, the first holding the sheet's lead, under Apps…
    /// why it opens the Account page where the plan locks it, and in their place the hub's
    /// asked-twice acts (`asked`, drawn by the shared renderer).
    fn actions_body(
        &self,
        kit: &Kit,
        row: &DeviceRow,
        asked: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_locked = self.is_apps_locked(cx);
        let mut asked = asked;
        let buttons = actions(row, self.offers(row))
            .into_iter()
            .enumerate()
            .filter_map(|(index, action)| {
                let Some(label) = action.label() else {
                    return asked.take();
                };
                let label = SharedString::from(label);
                let lead = (index == 0).then_some(&self.device_sheet.lead);
                let note = (action == Action::Apps && is_locked).then(|| {
                    kit.sentence(
                        "apps-locked",
                        app_shell::APPS_LOCKED_NOTE.into(),
                        kit.types.meta,
                        kit.colour("fg/muted"),
                    )
                });
                // Reset Name waits while a name save is under way.
                let waits = action == Action::ResetName && self.device_sheet.is_saving_name;
                let on_press = (!waits).then(|| {
                    press(cx, move |home, window, cx| {
                        home.device_action(action.clone(), window, cx)
                    })
                });
                let button = div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(size(kit.metrics.space_xs))
                    .child(kit.button_with(
                        ("device-action", index),
                        label.clone(),
                        label,
                        kit.sheet_button_look(),
                        lead,
                        on_press,
                    ))
                    .children(note);
                Some(button.into_any_element())
            });
        div()
            .flex()
            .flex_col()
            .gap(size(kit.metrics.space_s))
            .children(buttons)
            .into_any_element()
    }

    /// The Apps view: search field, loading progress or full-width selectable app rows with Enter
    /// badge on the first match, plus Retry on failure.
    fn apps_body(
        &self,
        kit: &Kit,
        apps: &AppsSheet,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let field = sheet_field(
            kit,
            "apps-search",
            app_shell::APPS_SEARCH,
            &self.device_sheet.apps_search,
            window,
            cx,
        );
        let first_match_id = apps.matching().first().map(|entry| entry.id.clone());
        let is_loading = apps.list.is_none();
        let hover = kit.colour("bg/hover");
        let lines: Vec<AnyElement> = apps
            .lines()
            .into_iter()
            .enumerate()
            .map(|(index, line)| match line {
                AppLine::Heading(title) => div()
                    .pt(size(if index == 0 { 0 } else { kit.metrics.space_s }))
                    .child(kit.heading(("apps-heading", index), 3, title.into()))
                    .into_any_element(),
                AppLine::App(entry) => {
                    let is_enter_target = first_match_id.as_deref() == Some(entry.id.as_str());
                    let name = SharedString::from(entry.name.clone());
                    let id = entry.id.clone();
                    let on_press = press(cx, move |home, window, cx| {
                        home.stream_from_sheet(id.clone(), window, cx)
                    });
                    let ring = crate::appearance::colour(kit.resolved.focus_ring_on("bg/raised"));
                    let row = crate::kit::pressable(
                        div()
                            .id(("app", index))
                            .role(Role::Button)
                            .aria_label(name.clone()),
                        None,
                        on_press,
                    );
                    kit.ringed(row, ring)
                        .w_full()
                        .child(
                            div()
                                .w_full()
                                .min_h(rem(kit.metrics.control_height))
                                .px(size(kit.metrics.space_m))
                                .py(size(6))
                                .rounded(size(kit.metrics.control_radius))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(size(kit.metrics.space_s))
                                .border(size(kit.metrics.rule_hairline))
                                .border_color(if is_enter_target {
                                    kit.colour("border/strong")
                                } else {
                                    kit.colour("border/subtle")
                                })
                                .bg(kit.colour("bg/base"))
                                .hover(move |style| style.bg(hover))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            kit.typed(div(), kit.types.body)
                                                .text_color(kit.colour("fg/primary"))
                                                .child(name),
                                        )
                                        .child(
                                            kit.typed(div(), kit.types.label)
                                                .text_color(kit.colour("fg/muted"))
                                                .child(entry.id.clone()),
                                        ),
                                )
                                .when(is_enter_target, |row| {
                                    row.child(
                                        kit.typed(div(), kit.types.label)
                                            .flex_none()
                                            .px(size(6))
                                            .py(size(2))
                                            .rounded(size(4))
                                            .border(size(kit.metrics.rule_hairline))
                                            .border_color(kit.colour("border/subtle"))
                                            .text_color(kit.colour("fg/muted"))
                                            .child(interface::ENTER_TO_STREAM),
                                    )
                                }),
                        )
                        .into_any_element()
                }
            })
            .collect();
        let list_box = (!lines.is_empty()).then(|| {
            div()
                .id("apps-list")
                .flex()
                .flex_col()
                .gap(size(kit.metrics.space_xs))
                .max_h(rem(300))
                .overflow_y_scroll()
                .children(lines)
        });
        let loading_bar = is_loading.then(|| {
            div()
                .flex()
                .items_center()
                .gap(size(kit.metrics.space_m))
                .child(kit.progress_bar("apps-progress", "apps-slide", app_shell::APPS_ASKING, 96))
                .child(
                    kit.sentence(
                        "apps-loading",
                        app_shell::APPS_ASKING.into(),
                        kit.types.meta,
                        kit.colour("fg/secondary"),
                    )
                    .a11y_synthetic_children(mark_ambient),
                )
        });
        let said = (!is_loading)
            .then(|| apps.sentence(stream::NO_MATCH, stream::MORE_APPS))
            .flatten()
            .map(|words| {
                kit.sentence(
                    "apps-said",
                    words.into(),
                    kit.types.meta,
                    kit.colour("fg/secondary"),
                )
                .a11y_synthetic_children(mark_ambient)
            });
        div()
            .flex()
            .flex_col()
            .gap(size(kit.metrics.space_s))
            .child(field)
            .children(loading_bar)
            .children(list_box)
            .children(said)
            .into_any_element()
    }

    /// Stream (where the search holds an identifier the list lacks) and Retry (when listing failed).
    fn apps_actions(&self, kit: &Kit, apps: &AppsSheet, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out = Vec::new();
        let has_error = apps
            .list
            .as_ref()
            .is_some_and(|list| list.apps.is_empty() && list.sentence.is_some());
        if has_error {
            let row = apps.row.clone();
            let on_retry = press(cx, move |home, window, cx| {
                home.open_apps(row.clone(), window, cx)
            });
            out.push(kit.button(
                "apps-retry",
                app_shell::RETRY.into(),
                app_shell::RETRY.into(),
                kit.sheet_button_look(),
                Some(on_retry),
            ));
        }
        if let Some(typed) = apps.typed_identifier() {
            let on_press = press(cx, move |home, window, cx| {
                home.stream_from_sheet(typed.clone(), window, cx)
            });
            out.push(kit.button(
                "apps-stream",
                app_shell::APPS_STREAM.into(),
                app_shell::APPS_STREAM.into(),
                kit.primary_button_look("bg/raised"),
                Some(on_press),
            ));
        }
        out
    }

    /// The Rename view: what the name is for, the field, saving state, and why the last save failed.
    fn rename_body(
        &self,
        kit: &Kit,
        rename: &RenameSheet,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let note = kit.sentence(
            "rename-note",
            app_shell::RENAME_NOTE.into(),
            kit.types.meta,
            kit.colour("fg/muted"),
        );
        let field = sheet_field(
            kit,
            "rename-field",
            app_shell::RENAME,
            &self.device_sheet.name_field,
            window,
            cx,
        );
        let saving = rename.is_saving.then(|| {
            kit.status_line(
                "rename-saving",
                Mark::Progress,
                interface::SAVING.into(),
                Voice::Told,
            )
        });
        let failure = rename.failure.clone().map(|sentence| {
            kit.status_line(
                "rename-failure",
                Mark::Failure,
                sentence.into(),
                Voice::Told,
            )
        });
        div()
            .flex()
            .flex_col()
            .gap(size(kit.metrics.space_m))
            .child(note)
            .child(field)
            .children(saving)
            .children(failure)
            .into_any_element()
    }

    /// Reset Name (with a name given), Cancel and Done, Done the sheet's one primary button;
    /// all wait while a save is under way, and Done while the field is empty.
    fn rename_actions(
        &self,
        kit: &Kit,
        rename: &RenameSheet,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let is_idle = !rename.is_saving && !self.device_sheet.is_saving_name;
        let is_empty =
            RenameSheet::name_for(&self.device_sheet.name_field.read(cx).value()).is_none();
        let mut buttons = Vec::new();
        if rename.has_given_name {
            let on_reset = is_idle
                .then(|| press(cx, |home, window, cx| home.rename_reset_pressed(window, cx)));
            buttons.push(kit.button(
                "rename-reset",
                app_shell::RESET_NAME.into(),
                app_shell::RESET_NAME.into(),
                kit.sheet_button_look(),
                on_reset,
            ));
        }
        let on_cancel: Option<Press> =
            is_idle.then(|| press(cx, |home, window, cx| home.close_device_sheet(window, cx)));
        buttons.push(kit.tracked_button(
            "rename-cancel",
            app::CANCEL.into(),
            kit.sheet_button_look(),
            &self.device_sheet.close,
            on_cancel,
        ));
        let on_done = (is_idle && !is_empty)
            .then(|| press(cx, |home, window, cx| home.rename_done_pressed(window, cx)));
        buttons.push(sheet::primary_button(
            kit,
            "rename-done",
            app_shell::DONE.into(),
            on_done,
        ));
        buttons
    }

    /// The Addresses view: every address of the row, with per-row Copy / Copied feedback.
    fn addresses_body(
        &self,
        kit: &Kit,
        row: &DeviceRow,
        copied_index: Option<usize>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lines = address_lines(row)
            .into_iter()
            .enumerate()
            .map(|(index, (kind, address))| {
                let is_copied = copied_index == Some(index);
                let spoken = SharedString::from(interface::copy_address(kind.label(), &address));
                let lead = (index == 0).then_some(&self.device_sheet.lead);
                let copied = address.clone();
                let on_copy = press(cx, move |home, window, cx| {
                    home.copy_address(index, copied.clone(), window, cx)
                });
                let words = div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(size(kit.metrics.space_xs))
                    .child(kit.sentence(
                        ("address-kind", index),
                        kind.label().into(),
                        kit.types.meta,
                        kit.colour("fg/muted"),
                    ))
                    .child(
                        kit.sentence(
                            ("address", index),
                            address.into(),
                            kit.types.body,
                            kit.colour("fg/primary"),
                        )
                        .font_family(kit.faces.mono),
                    );
                div()
                    .flex()
                    .items_center()
                    .gap(size(kit.metrics.space_m))
                    .py(size(kit.metrics.space_xs))
                    .child(words)
                    .child(kit.button_with(
                        ("address-copy", index),
                        if is_copied {
                            app_shell::COPIED.into()
                        } else {
                            app_shell::COPY.into()
                        },
                        spoken,
                        kit.sheet_button_look(),
                        lead,
                        Some(on_copy),
                    ))
                    .into_any_element()
            });
        div()
            .flex()
            .flex_col()
            .gap(size(kit.metrics.space_s))
            .child(kit.heading(("device-addresses", 0usize), 3, app::ADDRESSES.into()))
            .children(lines)
            .into_any_element()
    }
}

/// A button on the sheet's raised panel.
/// The renderer of a sheet's asked-twice acts: they draw at the start of its width, the sheet
/// hears of each press, and the arm the keyboard leaves is judged by the sheet's own blocks.
fn sheet_renderer(on_act: &OnAct, blocks_now: &BlocksNow, cx: &mut App) -> Blocks {
    Blocks::new(cx)
        .with_on_act(on_act.clone())
        .with_blocks_now(blocks_now.clone())
        .with_buttons_at_start()
        .with_sheet_ground()
}

/// A field of the sheet: its label over it, with focus ring and surface fill matching the sheet.
fn sheet_field(
    kit: &Kit,
    id: &'static str,
    label: &'static str,
    input: &Entity<InputState>,
    window: &Window,
    cx: &Context<Home>,
) -> AnyElement {
    let is_focused = input.focus_handle(cx).is_focused(window);
    div()
        .flex()
        .flex_col()
        .gap(size(kit.metrics.space_xs))
        .child(kit.sentence(
            (id, 0usize),
            label.into(),
            kit.types.meta,
            kit.colour("fg/secondary"),
        ))
        .child(div().w_full().max_w(rem(FIELD_WIDTH)).child(kit.text_input(
            input,
            is_focused,
            "bg/raised",
            None,
        )))
        .into_any_element()
}
