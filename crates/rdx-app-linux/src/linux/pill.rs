//! The session's toolbar (the pill) on Linux: the buttons and popovers that
//! `rdx_app_chrome::model::SessionModel` describes, drawn with GTK.
//!
//! The model decides every button, row, word and state. The pill only draws them and hands what
//! the person chose back to the window. Each choice is handed back later, from the main loop,
//! never from inside the widget's own signal, so the window can rebuild the popover without
//! pulling a widget out from under its handler.
//!
//! A popover that is open is updated in place while its rows keep their shape, so a slider
//! being dragged is not replaced under the pointer. Rows that change shape rebuild it.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gtk::glib;
use gtk::prelude::*;
use rdx_app_chrome::model::{
    MenuRow, MenuSection, PillItem, PillKind, Popover, RowAction, RowStyle, SessionModel,
};
use rdx_app_chrome::words;

use crate::pill_rules::{mic_icon_name, pill_accent_class, show_persistent_mic_indicator};

/// What the person did with the pill, for the window.
pub enum Choice {
    /// A button that opens no popover: Fullscreen, Disconnect, the agent's.
    Press(PillKind),
    /// A row of a popover. A slider's row comes with the value it was moved to.
    Row(RowAction, Option<u32>),
    /// A popover opened or closed: the window draws it and tells the core.
    Opened,
}

/// The symbolic icon each button shows.
fn icon(kind: PillKind, model: &SessionModel) -> &'static str {
    match kind {
        PillKind::Quality => "preferences-system-symbolic",
        PillKind::Keyboard => "input-keyboard-symbolic",
        PillKind::Clipboard => "edit-paste-symbolic",
        PillKind::Sound if model.is_muted => "audio-volume-muted-symbolic",
        PillKind::Sound => "audio-volume-high-symbolic",
        PillKind::Microphone => mic_icon_name(model.mic_active_indicator),
        PillKind::Display => "video-display-symbolic",
        PillKind::Fullscreen if model.is_fullscreen => "view-restore-symbolic",
        PillKind::Fullscreen => "view-fullscreen-symbolic",
        PillKind::Disconnect => "window-close-symbolic",
        PillKind::Path | PillKind::Agent => "",
    }
}

/// What decides whether an open popover can be updated in place: everything but the state
/// of its switches, radios and sliders.
#[derive(PartialEq, Eq)]
struct RowShape {
    id: String,
    title: String,
    kind: u8,
    is_enabled: bool,
    range: Option<(u32, u32, u32)>,
}

#[derive(PartialEq, Eq)]
struct SectionShape {
    id: &'static str,
    heading: Option<String>,
    note: Option<String>,
    rows: Vec<RowShape>,
}

fn shape(sections: &[MenuSection]) -> Vec<SectionShape> {
    sections
        .iter()
        .map(|section| SectionShape {
            id: section.id,
            heading: section.heading.clone(),
            note: section.note.clone(),
            rows: section
                .rows
                .iter()
                .map(|row| RowShape {
                    id: row.id.clone(),
                    title: row.title.clone(),
                    kind: match row.style {
                        RowStyle::Toggle(_) => 0,
                        RowStyle::Radio(_) => 1,
                        RowStyle::Button => 2,
                        RowStyle::Slider(_) => 3,
                        RowStyle::Meter(_) => 4,
                    },
                    is_enabled: row.is_enabled,
                    range: match &row.style {
                        RowStyle::Slider(slider) => Some((slider.min, slider.max, slider.step)),
                        _ => None,
                    },
                })
                .collect(),
        })
        .collect()
}

/// A row's widget, kept to update it in place.
enum RowWidget {
    Switch(gtk::Switch),
    Radio(gtk::CheckButton),
    Button,
    Slider {
        scale: gtk::Scale,
        text: gtk::Label,
        is_held: Rc<Cell<bool>>,
    },
    Meter {
        bar: gtk::LevelBar,
        label: gtk::Label,
    },
}

struct Open {
    kind: Popover,
    popover: gtk::Popover,
    shape: Vec<SectionShape>,
    rows: Vec<RowWidget>,
}

pub struct Pill {
    /// The persistent active-mic dot, the bar and the hint under it, at the top centre of the
    /// window.
    pub root: gtk::Box,
    /// Persistent pulsing red dot visible at the top edge when the microphone is live and the
    /// session pill is auto-hidden.
    mic_indicator: gtk::Box,
    mic_active: Cell<bool>,
    revealer: gtk::Revealer,
    bar: gtk::Box,
    hint: gtk::Label,
    buttons: RefCell<Vec<(PillItem, gtk::Button)>>,
    open: RefCell<Option<Open>>,
    /// Set while the pill writes a state into a widget, so its signal is not a choice.
    is_updating: Rc<Cell<bool>>,
    chosen: Rc<dyn Fn(Choice)>,
    me: RefCell<Weak<Pill>>,
}

impl Pill {
    pub fn new(chosen: impl Fn(Choice) + 'static) -> Rc<Pill> {
        let mic_indicator = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        mic_indicator.add_css_class("rdx-mic-indicator");
        mic_indicator.set_halign(gtk::Align::Center);
        mic_indicator.set_valign(gtk::Align::Start);
        mic_indicator.set_can_target(false);
        mic_indicator.set_visible(false);
        mic_indicator.update_property(&[gtk::accessible::Property::Label(words::MIC_LIVE)]);

        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        bar.add_css_class("rdx-pill");
        bar.set_halign(gtk::Align::Center);
        let hint = gtk::Label::new(None);
        hint.add_css_class("rdx-hint");
        hint.set_halign(gtk::Align::Center);
        hint.set_can_target(false);
        hint.set_visible(false);
        let tray = gtk::Box::new(gtk::Orientation::Vertical, 6);
        tray.set_halign(gtk::Align::Center);
        tray.append(&bar);
        tray.append(&hint);
        let revealer = gtk::Revealer::new();
        revealer.set_transition_type(gtk::RevealerTransitionType::SlideDown);
        revealer.set_child(Some(&tray));
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.set_halign(gtk::Align::Center);
        root.set_valign(gtk::Align::Start);
        root.set_margin_top(6);
        root.append(&mic_indicator);
        root.append(&revealer);
        let pill = Rc::new(Pill {
            root,
            mic_indicator,
            mic_active: Cell::new(false),
            revealer,
            bar,
            hint,
            buttons: RefCell::default(),
            open: RefCell::default(),
            is_updating: Rc::new(Cell::new(false)),
            chosen: Rc::new(chosen),
            me: RefCell::default(),
        });
        *pill.me.borrow_mut() = Rc::downgrade(&pill);
        pill
    }

    /// Hands `choice` to the window from the main loop, after the signal that made it.
    fn choose(&self, choice: Choice) {
        let chosen = Rc::clone(&self.chosen);
        glib::idle_add_local_once(move || chosen(choice));
    }

    fn choice_handler(&self) -> impl Fn(Choice) + Clone + 'static {
        let chosen = Rc::clone(&self.chosen);
        move |choice| {
            let chosen = Rc::clone(&chosen);
            glib::idle_add_local_once(move || chosen(choice));
        }
    }

    pub fn is_shown(&self) -> bool {
        self.revealer.reveals_child()
    }

    pub fn show(&self, is_shown: bool) {
        // A popover keeps its bar.
        let is_shown = is_shown || self.open.borrow().is_some();
        self.revealer.set_reveal_child(is_shown);
        self.sync_mic_indicator();
    }

    pub fn focus_first(&self) -> bool {
        self.buttons
            .borrow()
            .first()
            .is_some_and(|(_, button)| button.grab_focus())
    }

    pub fn update_mic_meter(&self, percent: u32) {
        let open = self.open.borrow();
        let Some(open) = open.as_ref() else {
            return;
        };
        if open.kind != Popover::Microphone {
            return;
        }
        for widget in &open.rows {
            if let RowWidget::Meter { bar, .. } = widget {
                bar.set_value(f64::from(percent));
            }
        }
    }

    fn sync_mic_indicator(&self) {
        let show = show_persistent_mic_indicator(self.mic_active.get(), self.is_shown());
        self.mic_indicator.set_visible(show);
    }

    pub fn open_kind(&self) -> Option<Popover> {
        self.open.borrow().as_ref().map(|open| open.kind)
    }

    /// Whether the bar is under this point of the overlay, with a margin around it.
    pub fn contains(&self, overlay: &impl IsA<gtk::Widget>, x: f64, y: f64) -> bool {
        if !self.is_shown() {
            return false;
        }
        let Some(bounds) = self.root.compute_bounds(overlay) else {
            return false;
        };
        let margin = 24.0;
        x >= f64::from(bounds.x()) - margin
            && x <= f64::from(bounds.x() + bounds.width()) + margin
            && y <= f64::from(bounds.y() + bounds.height()) + margin
    }

    /// Draws what the model says now.
    pub fn refresh(&self, model: &SessionModel, is_over: bool) {
        if is_over {
            self.mic_active.set(false);
            self.mic_indicator.set_visible(false);
            self.close();
            self.revealer.set_reveal_child(false);
            self.root.set_visible(false);
            return;
        }
        self.mic_active.set(model.mic_active_indicator);
        self.root.set_visible(true);
        self.refresh_bar(model);
        self.sync_mic_indicator();
        match model.hint() {
            Some(hint) => {
                self.hint.set_text(&hint);
                self.hint.set_visible(true);
            }
            None => self.hint.set_visible(false),
        }
        self.refresh_popover(model);
    }

    fn refresh_bar(&self, model: &SessionModel) {
        let items = model.pill_items();
        let is_same_kinds = {
            let buttons = self.buttons.borrow();
            buttons.len() == items.len()
                && buttons
                    .iter()
                    .zip(&items)
                    .all(|((shown, _), item)| shown.kind == item.kind)
        };
        if !is_same_kinds {
            self.close();
            self.rebuild_bar(&items, model);
            return;
        }
        let mut buttons = self.buttons.borrow_mut();
        for ((shown, button), item) in buttons.iter_mut().zip(items) {
            Self::dress(button, &item, model);
            *shown = item;
        }
    }

    fn rebuild_bar(&self, items: &[PillItem], model: &SessionModel) {
        while let Some(child) = self.bar.first_child() {
            self.bar.remove(&child);
        }
        let mut buttons = Vec::new();
        for item in items {
            let button = gtk::Button::new();
            button.add_css_class("flat");
            button.set_focus_on_click(false);
            Self::dress(&button, item, model);
            let kind = item.kind;
            let me = self.me.borrow().clone();
            button.connect_clicked(move |button| {
                let Some(me) = me.upgrade() else {
                    return;
                };
                match kind.popover() {
                    Some(popover) => me.toggle(popover, button),
                    None => me.choose(Choice::Press(kind)),
                }
            });
            self.bar.append(&button);
            buttons.push((item.clone(), button));
        }
        *self.buttons.borrow_mut() = buttons;
    }

    fn dress(button: &gtk::Button, item: &PillItem, model: &SessionModel) {
        match &item.text {
            Some(text) => {
                let label = if item.kind == PillKind::Path || item.kind == PillKind::Agent {
                    format!("\u{25CF} {text}")
                } else {
                    text.clone()
                };
                button.set_label(&label);
            }
            None => {
                let name = icon(item.kind, model);
                if name.is_empty() {
                    // The path before the core named it, and the agent's: a dot, said in full.
                    button.set_label("\u{25CF}");
                } else {
                    button.set_icon_name(name);
                }
            }
        }
        button.set_tooltip_text(Some(&item.spoken));
        button.update_property(&[gtk::accessible::Property::Label(&item.spoken)]);
        let accent = pill_accent_class(item.is_live, item.is_amber);
        if accent == Some("rdx-live") {
            button.add_css_class("rdx-live");
        } else {
            button.remove_css_class("rdx-live");
        }
        if accent == Some("rdx-amber") {
            button.add_css_class("rdx-amber");
        } else {
            button.remove_css_class("rdx-amber");
        }
        if item.kind == PillKind::Agent {
            button.add_css_class("rdx-agent");
        } else {
            button.remove_css_class("rdx-agent");
        }
    }

    fn button_for(&self, popover: Popover) -> Option<gtk::Button> {
        self.buttons
            .borrow()
            .iter()
            .find(|(item, _)| item.kind.popover() == Some(popover))
            .map(|(_, button)| button.clone())
    }

    fn toggle(&self, popover: Popover, button: &gtk::Button) {
        let was = self.open_kind();
        self.close();
        if was != Some(popover) {
            self.show_popover(popover, button);
        }
    }

    /// Opens `popover` under its button, as the window asks (the quality notice's toast).
    pub fn open_popover(&self, popover: Popover) {
        if self.open_kind() == Some(popover) {
            return;
        }
        self.close();
        self.revealer.set_reveal_child(true);
        if let Some(button) = self.button_for(popover) {
            self.show_popover(popover, &button);
        }
    }

    fn show_popover(&self, kind: Popover, button: &gtk::Button) {
        let popover = gtk::Popover::new();
        popover.set_parent(button);
        popover.set_position(gtk::PositionType::Bottom);
        popover.set_has_arrow(true);
        let me = self.me.borrow().clone();
        popover.connect_closed(move |popover| {
            // A popover closed by a click outside it or Escape.
            if let Some(me) = me.upgrade() {
                let is_this = me
                    .open
                    .borrow()
                    .as_ref()
                    .is_some_and(|open| open.popover == *popover);
                if is_this {
                    me.close();
                }
            }
        });
        *self.open.borrow_mut() = Some(Open {
            kind,
            popover: popover.clone(),
            shape: Vec::new(),
            rows: Vec::new(),
        });
        self.choose(Choice::Opened);
        // Its content comes with the window's next refresh, which the choice above asks for.
        popover.popup();
    }

    /// Closes the open popover, if one is.
    pub fn close(&self) {
        let Some(open) = self.open.borrow_mut().take() else {
            return;
        };
        let popover = open.popover;
        // Unparented after it has closed, from the main loop.
        glib::idle_add_local_once(move || {
            popover.popdown();
            popover.unparent();
        });
        self.choose(Choice::Opened);
    }

    fn refresh_popover(&self, model: &SessionModel) {
        let Some(kind) = self.open_kind() else {
            return;
        };
        let sections = model.sections(kind);
        if sections.is_empty() {
            self.close();
            return;
        }
        let new_shape = shape(&sections);
        let is_same = self
            .open
            .borrow()
            .as_ref()
            .is_some_and(|open| open.shape == new_shape);
        if is_same {
            self.update_rows(&sections);
            return;
        }
        let (content, rows) = self.build(&sections);
        if let Some(open) = self.open.borrow_mut().as_mut() {
            // A popover taller than its window is not placed at all on Wayland (the quality
            // menu opened nothing on a Pi), so the content scrolls inside the window's height.
            let window_height = open
                .popover
                .root()
                .map(|root| root.height())
                .filter(|height| *height > 0)
                .unwrap_or(600);
            let scroller = gtk::ScrolledWindow::new();
            scroller.set_hscrollbar_policy(gtk::PolicyType::Never);
            scroller.set_propagate_natural_height(true);
            scroller.set_propagate_natural_width(true);
            scroller.set_max_content_height((window_height - 120).max(200));
            scroller.set_child(Some(&content));
            open.popover.set_child(Some(&scroller));
            open.shape = new_shape;
            open.rows = rows;
        }
    }

    fn update_rows(&self, sections: &[MenuSection]) {
        let open = self.open.borrow();
        let Some(open) = open.as_ref() else {
            return;
        };
        self.is_updating.set(true);
        let rows = sections.iter().flat_map(|section| &section.rows);
        for (row, widget) in rows.zip(&open.rows) {
            match (&row.style, widget) {
                (RowStyle::Toggle(is_on), RowWidget::Switch(switch)) => {
                    if switch.is_active() != *is_on {
                        switch.set_active(*is_on);
                    }
                }
                (RowStyle::Radio(is_on), RowWidget::Radio(check)) => {
                    if check.is_active() != *is_on {
                        check.set_active(*is_on);
                    }
                }
                (
                    RowStyle::Slider(slider),
                    RowWidget::Slider {
                        scale,
                        text,
                        is_held,
                    },
                ) => {
                    text.set_text(&slider.text);
                    if !is_held.get() && scale.value().round() as u32 != slider.value {
                        scale.set_value(f64::from(slider.value));
                    }
                }
                (RowStyle::Meter(percent), RowWidget::Meter { bar, label }) => {
                    bar.set_value(f64::from(*percent));
                    label.set_text(&row.title);
                }
                _ => {}
            }
        }
        self.is_updating.set(false);
    }

    fn build(&self, sections: &[MenuSection]) -> (gtk::Box, Vec<RowWidget>) {
        let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
        content.set_margin_top(8);
        content.set_margin_bottom(8);
        content.set_margin_start(8);
        content.set_margin_end(8);
        content.set_width_request(260);
        let mut widgets = Vec::new();
        self.is_updating.set(true);
        for (index, section) in sections.iter().enumerate() {
            if index > 0 {
                content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            }
            if let Some(heading) = &section.heading {
                let label = gtk::Label::new(Some(heading));
                label.set_xalign(0.0);
                label.add_css_class("heading");
                content.append(&label);
            }
            let mut group: Option<gtk::CheckButton> = None;
            for row in &section.rows {
                let (widget, kept) = self.row(row, &mut group);
                content.append(&widget);
                widgets.push(kept);
            }
            if let Some(note) = &section.note {
                let label = gtk::Label::new(Some(note));
                label.set_xalign(0.0);
                label.set_wrap(true);
                label.set_max_width_chars(36);
                label.add_css_class("dim-label");
                content.append(&label);
            }
        }
        self.is_updating.set(false);
        (content, widgets)
    }

    fn row(&self, row: &MenuRow, group: &mut Option<gtk::CheckButton>) -> (gtk::Widget, RowWidget) {
        let choose = self.choice_handler();
        let is_updating = Rc::clone(&self.is_updating);
        let action = row.action.clone();
        let closes = row.closes_popover;
        let me = self.me.borrow().clone();
        let chosen = move |value: Option<u32>| {
            if is_updating.get() {
                return;
            }
            if closes {
                if let Some(me) = me.upgrade() {
                    me.close();
                }
            }
            choose(Choice::Row(action.clone(), value));
        };
        let (widget, kept): (gtk::Widget, RowWidget) = match &row.style {
            RowStyle::Toggle(is_on) => {
                let line = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                let title = gtk::Label::new(Some(&row.title));
                title.set_xalign(0.0);
                title.set_hexpand(true);
                let switch = gtk::Switch::new();
                switch.set_active(*is_on);
                switch.set_valign(gtk::Align::Center);
                switch.connect_active_notify(move |_| chosen(None));
                line.append(&title);
                line.append(&switch);
                (line.upcast(), RowWidget::Switch(switch))
            }
            RowStyle::Radio(is_on) => {
                let check = gtk::CheckButton::with_label(&row.title);
                if let Some(first) = group.as_ref() {
                    check.set_group(Some(first));
                } else {
                    *group = Some(check.clone());
                }
                check.set_active(*is_on);
                check.connect_toggled(move |check| {
                    if check.is_active() {
                        chosen(None);
                    }
                });
                (check.clone().upcast(), RowWidget::Radio(check))
            }
            RowStyle::Button => {
                let button = gtk::Button::with_label(&row.title);
                button.add_css_class("flat");
                if let Some(label) = button.child().and_downcast::<gtk::Label>() {
                    label.set_xalign(0.0);
                }
                button.connect_clicked(move |_| chosen(None));
                (button.upcast(), RowWidget::Button)
            }
            RowStyle::Slider(slider) => {
                let column = gtk::Box::new(gtk::Orientation::Vertical, 2);
                let line = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                let title = gtk::Label::new(Some(&row.title));
                title.set_xalign(0.0);
                title.set_hexpand(true);
                let text = gtk::Label::new(Some(&slider.text));
                text.add_css_class("numeric");
                line.append(&title);
                line.append(&text);
                let scale = gtk::Scale::with_range(
                    gtk::Orientation::Horizontal,
                    f64::from(slider.min),
                    f64::from(slider.max),
                    f64::from(slider.step.max(1)),
                );
                scale.set_draw_value(false);
                scale.set_increments(
                    f64::from(slider.step.max(1)),
                    f64::from(slider.large_step.max(1)),
                );
                scale.set_value(f64::from(slider.value));
                let is_held = Rc::new(Cell::new(false));
                let press = gtk::GestureClick::new();
                press.set_propagation_phase(gtk::PropagationPhase::Capture);
                let held = Rc::clone(&is_held);
                press.connect_pressed(move |_, _, _, _| held.set(true));
                let held = Rc::clone(&is_held);
                press.connect_unpaired_release(move |_, _, _, _, _| held.set(false));
                let held = Rc::clone(&is_held);
                press.connect_released(move |_, _, _, _| held.set(false));
                scale.add_controller(press);
                let (min, step) = (slider.min, slider.step.max(1));
                let last = Cell::new(slider.value);
                scale.connect_value_changed(move |scale| {
                    let raw = scale.value().max(f64::from(min)) - f64::from(min);
                    let value = min + ((raw / f64::from(step)).round() as u32) * step;
                    if last.replace(value) != value {
                        chosen(Some(value));
                    }
                });
                column.append(&line);
                column.append(&scale);
                (
                    column.upcast(),
                    RowWidget::Slider {
                        scale,
                        text,
                        is_held,
                    },
                )
            }
            RowStyle::Meter(percent) => {
                let line = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                let label = gtk::Label::new(Some(&row.title));
                label.set_xalign(0.0);
                label.add_css_class("dim-label");
                let bar = gtk::LevelBar::for_interval(0.0, 100.0);
                bar.set_mode(gtk::LevelBarMode::Continuous);
                bar.set_value(f64::from(*percent));
                bar.set_hexpand(true);
                bar.set_valign(gtk::Align::Center);
                bar.add_css_class("rdx-mic-meter");
                line.append(&label);
                line.append(&bar);
                (line.upcast(), RowWidget::Meter { bar, label })
            }
        };
        widget.set_sensitive(row.is_enabled);
        widget.update_property(&[gtk::accessible::Property::Label(&row.spoken)]);
        (widget, kept)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_app_chrome::model::SliderRow;

    fn section(style: RowStyle, is_enabled: bool) -> Vec<MenuSection> {
        vec![MenuSection {
            id: "quality",
            heading: None,
            note: None,
            rows: vec![MenuRow {
                id: "scale".to_owned(),
                title: "Resolution".to_owned(),
                spoken: "Resolution".to_owned(),
                style,
                is_enabled,
                closes_popover: false,
                action: RowAction::None,
            }],
        }]
    }

    fn slider(value: u32) -> RowStyle {
        RowStyle::Slider(SliderRow {
            min: 10,
            max: 100,
            step: 5,
            large_step: 20,
            value,
            text: format!("{value}%"),
        })
    }

    #[test]
    fn a_popover_whose_states_move_keeps_its_widgets() {
        // A slider being dragged must not be rebuilt under the pointer.
        assert!(shape(&section(slider(40), true)) == shape(&section(slider(75), true)));
        let on = section(RowStyle::Toggle(true), true);
        let off = section(RowStyle::Toggle(false), true);
        assert!(shape(&on) == shape(&off));
        assert!(
            shape(&section(RowStyle::Meter(10), true))
                == shape(&section(RowStyle::Meter(85), true))
        );
    }

    #[test]
    fn a_popover_whose_rows_change_is_built_again() {
        assert!(shape(&section(slider(40), true)) != shape(&section(slider(40), false)));
        let toggle = section(RowStyle::Toggle(true), true);
        let radio = section(RowStyle::Radio(true), true);
        assert!(shape(&toggle) != shape(&radio));
    }
}
