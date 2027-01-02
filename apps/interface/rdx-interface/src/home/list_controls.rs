//! The Computers page's list controls beside the search field: Refresh, and Show Groups…,
//! which opens a sheet ([`crate::sheet`]) with one checkbox for each group of the list, and the
//! Show on a hidden group's line. Which groups are hidden is the core's (`hidden_groups`,
//! `set_group_hidden`, saved beside the viewer's settings and shared with `rdx tui` and the
//! command line); nothing here keeps a copy of it, so a group hidden elsewhere can be shown
//! here. Everything runs on the main thread and returns at once.

use super::Home;
use crate::appearance::colour;
use crate::kit::{ChoiceLook, Kit, press, pressable, size};
use crate::sheet::{self, Modal, Parts};
use gpui::{
    AnyElement, Context, FocusHandle, Focusable, InteractiveElement, IntoElement, ParentElement,
    Role, SharedString, StatefulInteractiveElement, Styled, Toggled, Window, div,
};
use rdx_app_chrome::home::{filter_choice, is_group_shown};
use rdx_app_chrome::hub::{Act, Page};
use rdx_viewer_core::facade::{DeviceGroup, HiddenGroup, TailscaleFilterMode, group_title};
use rdx_words::app_shell;

/// What the controls keep while the window lives.
pub(super) struct ListControls {
    /// Refresh, which keeps the keyboard it was pressed with.
    pub(super) refresh: FocusHandle,
    /// Show Groups…: the keyboard goes back to it as the sheet closes.
    pub(super) opener: FocusHandle,
    /// Paste Guest Link, where the row has it: tracked while it is enabled, so the window knows
    /// the row holds the keyboard.
    pub(super) paste: FocusHandle,
    pub(super) filter_modes: Vec<FocusHandle>,
    is_open: bool,
    modal: Modal,
    /// Done, at the sheet's foot: what takes the keyboard where nothing else in it can.
    done: FocusHandle,
    /// One checkbox for each group, in the list's order ([`DeviceGroup::ALL`]).
    checks: Vec<FocusHandle>,
}

impl ListControls {
    pub(super) fn new(cx: &mut Context<Home>) -> Self {
        Self {
            refresh: cx.focus_handle().tab_stop(true),
            opener: cx.focus_handle().tab_stop(true),
            paste: cx.focus_handle().tab_stop(true),
            filter_modes: TailscaleFilterMode::ALL
                .iter()
                .map(|_| cx.focus_handle().tab_stop(true))
                .collect(),
            is_open: false,
            modal: Modal::new(cx),
            done: cx.focus_handle().tab_stop(true),
            checks: DeviceGroup::ALL
                .iter()
                .map(|_| cx.focus_handle().tab_stop(true))
                .collect(),
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.is_open
    }
}

impl Home {
    pub(super) fn set_tailscale_filter_mode(
        &mut self,
        mode: TailscaleFilterMode,
        cx: &mut Context<Self>,
    ) {
        if let Some(directory) = &self.directory {
            directory.set_filter_mode(mode);
        }
        cx.notify();
    }

    pub(super) fn toggle_tracked_device(
        &mut self,
        row_id: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(directory) = &self.directory {
            directory.toggle_tracked(row_id.to_owned(), name.to_owned());
        }
        cx.notify();
    }

    /// Refresh: the list reads again as Retry has it, the hub reads the page's own again, and
    /// the keyboard stays on the button. Where no directory runs, one starts.
    pub(super) fn refresh_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reread_list(window, cx);
        self.hub.update(cx, |hub, cx| {
            hub.act(Page::Devices, Act::Refresh, "", "", window, cx)
        });
        window.focus(&self.list_controls.refresh, cx);
        cx.notify();
    }

    /// Show Groups…: the sheet opens over the window. Nothing opens over another sheet or the
    /// Welcome. The first checkbox takes the keyboard on the frame after the one that first
    /// draws the sheet, so that a screen reader sees the dialog appear and then focus land in
    /// it (as for the pairing sheet).
    pub(super) fn open_groups_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_covered() {
            return;
        }
        self.list_controls.is_open = true;
        cx.on_next_frame(window, |home, window, cx| {
            if home.list_controls.is_open
                && let Some(first) = home.list_controls.checks.first()
            {
                window.focus(first, cx);
            }
        });
        cx.notify();
    }

    /// Done or Escape: the sheet closes and the keyboard goes back to Show Groups….
    pub(super) fn close_groups_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.list_controls.is_open {
            return;
        }
        self.list_controls.is_open = false;
        window.focus(&self.list_controls.opener, cx);
        cx.notify();
    }

    /// The checkbox of the group at `index` of [`DeviceGroup::ALL`]: the group is hidden if it
    /// was shown and shown if it was hidden, at once; the list reads again on the directory's
    /// wake. The keyboard stays on the checkbox.
    pub(super) fn toggle_group(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(directory) = &self.directory else {
            return;
        };
        if let Some((group, hides)) = filter_choice(index, &directory.hidden_groups()) {
            directory.set_group_hidden(group, hides);
        }
        cx.notify();
    }

    /// Show on a hidden group's line: the group is shown, and the keyboard goes to the search
    /// field, the page's own place, since the button goes with the line.
    pub(super) fn show_group(
        &mut self,
        group: DeviceGroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(directory) = &self.directory {
            directory.set_group_hidden(group, false);
        }
        window.focus(&self.search.focus_handle(cx), cx);
        cx.notify();
    }

    /// The sheet's Tab: only among its own controls, wrapping.
    pub(super) fn advance_in_groups_sheet(
        &self,
        is_forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let controls = &self.list_controls;
        controls
            .modal
            .advance(is_forward, &controls.done, window, cx);
    }

    /// What held the keyboard in the sheet went: Done takes it.
    pub(super) fn recover_in_groups_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.list_controls.done, cx);
    }

    /// The sheet as it draws now, while it is open.
    pub(super) fn groups_sheet_element(
        &self,
        kit: &Kit,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let controls = &self.list_controls;
        if !controls.is_open {
            return None;
        }
        let hidden: Vec<HiddenGroup> = self
            .directory
            .as_ref()
            .map(|directory| directory.hidden_groups())
            .unwrap_or_default();
        let ring = colour(kit.resolved.focus_ring_on("bg/raised"));
        let boxes = DeviceGroup::ALL
            .into_iter()
            .zip(&controls.checks)
            .enumerate()
            .map(|(index, (group, focus))| {
                let is_shown = is_group_shown(group, &hidden);
                let title = SharedString::from(group_title(group));
                let element = div()
                    .id(("show-group-box", index))
                    .role(Role::CheckBox)
                    .aria_label(title.clone())
                    .aria_toggled(if is_shown {
                        Toggled::True
                    } else {
                        Toggled::False
                    });
                let on_press = press(cx, move |home: &mut Home, _, cx| {
                    home.toggle_group(index, cx)
                });
                kit.checkbox_face(
                    pressable(element, Some(focus), on_press),
                    title,
                    ChoiceLook {
                        is_chosen: is_shown,
                        is_enabled: true,
                        ink: kit.colour("fg/primary"),
                        ring,
                    },
                )
                .into_any_element()
            });
        let body = div()
            .flex()
            .flex_col()
            .gap(size(4))
            .children(boxes)
            .into_any_element();
        let on_close = press(cx, |home, window, cx| home.close_groups_sheet(window, cx));
        let done = kit.tracked_button(
            "show-groups-done",
            app_shell::DONE.into(),
            kit.sheet_button_look(),
            &controls.done,
            Some(on_close.clone()),
        );
        Some(sheet::sheet(
            kit,
            &controls.modal,
            Parts {
                id: "show-groups",
                title: app_shell::SHOW_GROUPS_TITLE.into(),
                body: vec![body],
                actions: vec![done],
                heading: None,
                first: controls.done.clone(),
                on_cancel: on_close,
            },
        ))
    }
}
