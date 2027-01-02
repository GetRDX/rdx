mod a11y;
mod blink;
mod buffer;
#[cfg(test)]
mod tests;

use a11y::A11yTextRuns;
use blink::{BlinkCursor, CURSOR_WIDTH};
use buffer::TextBuffer;
use gpui::{
    AccessibleAction, App, AppContext, Bounds, ClipboardItem, Context, CursorStyle, Element,
    ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, GlobalElementId, Hsla, InspectorElementId, InteractiveElement, IntoElement,
    KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad,
    ParentElement, Pixels, Point, Render, RenderOnce, Role, ShapedLine, SharedString,
    StatefulInteractiveElement, Style, Styled, Subscription, TextAlign, TextRun, UTF16Selection,
    UnderlineStyle, Window, accesskit, actions, div, fill, point, prelude::FluentBuilder as _, px,
    relative, size,
};
use std::ops::Range;

pub use blink::{CursorBlink, set_cursor_blink};

pub const CONTEXT: &str = "Input";
const EDITOR_ELEMENT_ID: &str = "input-state";

actions!(
    text_input,
    [
        Backspace,
        Delete,
        DeleteToBeginningOfLine,
        DeleteToEndOfLine,
        DeleteToPreviousWordStart,
        DeleteToNextWordEnd,
        Enter,
        ShiftEnter,
        SecondaryEnter,
        Escape,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        MoveToPreviousWord,
        MoveToNextWord,
        SelectToPreviousWordStart,
        SelectToNextWordEnd,
        Home,
        End,
        SelectToStartOfLine,
        SelectToEndOfLine,
        SelectAll,
        Copy,
        Cut,
        Paste,
        Undo,
        Redo,
        ShowCharacterPalette,
    ]
);

pub fn init(cx: &mut App) {
    blink::init_global(cx);
    let context = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, context),
        KeyBinding::new("shift-backspace", Backspace, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("ctrl-backspace", Backspace, context),
        KeyBinding::new("delete", Delete, context),
        KeyBinding::new("shift-delete", Delete, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-backspace", DeleteToBeginningOfLine, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-delete", DeleteToEndOfLine, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("ctrl-k", DeleteToEndOfLine, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("alt-backspace", DeleteToPreviousWordStart, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-backspace", DeleteToPreviousWordStart, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("alt-delete", DeleteToNextWordEnd, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-delete", DeleteToNextWordEnd, context),
        KeyBinding::new("enter", Enter, context),
        KeyBinding::new("shift-enter", ShiftEnter, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-enter", SecondaryEnter, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-enter", SecondaryEnter, context),
        KeyBinding::new("escape", Escape, context),
        KeyBinding::new("left", Left, context),
        KeyBinding::new("right", Right, context),
        KeyBinding::new("shift-left", SelectLeft, context),
        KeyBinding::new("shift-right", SelectRight, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("alt-left", MoveToPreviousWord, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("alt-right", MoveToNextWord, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-left", MoveToPreviousWord, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-right", MoveToNextWord, context),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        KeyBinding::new("alt-shift-left", SelectToPreviousWordStart, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-shift-left", SelectToPreviousWordStart, context),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        KeyBinding::new("alt-shift-right", SelectToNextWordEnd, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-shift-right", SelectToNextWordEnd, context),
        KeyBinding::new("home", Home, context),
        KeyBinding::new("end", End, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-home", Home, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-end", End, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-left", Home, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-right", End, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-up", Home, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-down", End, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("ctrl-a", Home, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("ctrl-e", End, context),
        KeyBinding::new("shift-home", SelectToStartOfLine, context),
        KeyBinding::new("shift-end", SelectToEndOfLine, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-shift-home", SelectToStartOfLine, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-shift-end", SelectToEndOfLine, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("shift-cmd-left", SelectToStartOfLine, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("shift-cmd-right", SelectToEndOfLine, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-shift-up", SelectToStartOfLine, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-shift-down", SelectToEndOfLine, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("ctrl-shift-a", SelectToStartOfLine, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("ctrl-shift-e", SelectToEndOfLine, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-a", SelectAll, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-a", SelectAll, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-c", Copy, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-c", Copy, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-x", Cut, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-x", Cut, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-v", Paste, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-v", Paste, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-z", Undo, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-shift-z", Redo, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-z", Undo, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-y", Redo, context),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-shift-z", Redo, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, context),
    ]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Change,
    PressEnter { secondary: bool, shift: bool },
    Focus,
    Blur,
}

#[derive(Clone, Debug)]
pub struct InputAccessibility {
    role: Option<Role>,
    label: Option<SharedString>,
    placeholder: Option<SharedString>,
    accessibility_id: Option<SharedString>,
    value_exposed: bool,
}

impl InputAccessibility {
    pub fn new(role: Option<Role>) -> Self {
        Self {
            role,
            label: None,
            placeholder: None,
            accessibility_id: None,
            value_exposed: true,
        }
    }

    pub fn with_label(mut self, label: Option<SharedString>) -> Self {
        self.label = label;
        self
    }

    pub fn with_placeholder(mut self, placeholder: Option<SharedString>) -> Self {
        self.placeholder = placeholder;
        self
    }

    pub fn with_accessibility_id(mut self, id: Option<SharedString>) -> Self {
        self.accessibility_id = id;
        self
    }

    pub fn with_value_exposed(mut self, exposed: bool) -> Self {
        self.value_exposed = exposed;
        self
    }

    pub fn value_exposed(&self) -> bool {
        self.value_exposed
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct InputEditorStyle {
    pub foreground: Hsla,
    pub muted_foreground: Hsla,
    pub selection: Hsla,
    pub caret: Hsla,
}

pub struct InputState {
    focus_handle: FocusHandle,
    buffer: TextBuffer,
    placeholder: SharedString,
    style: InputEditorStyle,
    accessibility: Option<InputAccessibility>,
    blink_cursor: Entity<BlinkCursor>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    scroll_x: Pixels,
    is_selecting: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<InputEvent> for InputState {}

impl Focusable for InputState {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl InputState {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        let blink_cursor = cx.new(BlinkCursor::new);
        let subscriptions = vec![
            cx.observe(&blink_cursor, |_, _, cx| cx.notify()),
            cx.on_focus(&focus_handle, window, Self::on_focus),
            cx.on_blur(&focus_handle, window, Self::on_blur),
        ];
        Self {
            focus_handle,
            buffer: TextBuffer::new(false),
            placeholder: SharedString::default(),
            style: InputEditorStyle::default(),
            accessibility: None,
            blink_cursor,
            last_layout: None,
            last_bounds: None,
            scroll_x: px(0.),
            is_selecting: false,
            _subscriptions: subscriptions,
        }
    }

    pub fn placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    pub fn masked(mut self, masked: bool) -> Self {
        self.buffer.set_masked(masked);
        self
    }

    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.placeholder = placeholder.into();
        cx.notify();
    }

    pub fn set_value(
        &mut self,
        value: impl AsRef<str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.buffer.set_value(value.as_ref());
        self.last_layout = None;
        self.scroll_x = px(0.);
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    pub fn set_editor_style(&mut self, style: InputEditorStyle) {
        self.style = style;
    }

    pub fn set_accessibility(&mut self, accessibility: InputAccessibility) {
        self.accessibility = Some(accessibility);
    }

    pub fn value(&self) -> &str {
        self.buffer.text()
    }

    pub fn text(&self) -> &str {
        self.buffer.text()
    }

    fn on_focus(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.blink_cursor.update(cx, |cursor, cx| cursor.start(cx));
        cx.emit(InputEvent::Focus);
        cx.notify();
    }

    fn on_blur(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.is_selecting = false;
        self.blink_cursor.update(cx, |cursor, cx| cursor.stop(cx));
        cx.emit(InputEvent::Blur);
        cx.notify();
    }

    fn pause_blink(&self, cx: &mut Context<Self>) {
        self.blink_cursor.update(cx, |cursor, cx| cursor.pause(cx));
    }

    fn show_cursor(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.is_focused(window)
            && window.is_window_active()
            && self.blink_cursor.read(cx).visible()
    }

    fn finish_selection_change(&mut self, changed: bool, window: &Window, cx: &mut Context<Self>) {
        if changed {
            self.pause_blink(cx);
            window.notify_text_selection_changed(&self.focus_handle);
            cx.notify();
        }
    }

    fn finish_text_change(&mut self, changed: bool, window: &Window, cx: &mut Context<Self>) {
        if changed {
            self.pause_blink(cx);
            window.notify_text_input_changed(&self.focus_handle);
            cx.emit(InputEvent::Change);
            cx.notify();
        }
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.buffer.move_left();
        self.finish_selection_change(changed, window, cx);
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.buffer.move_right();
        self.finish_selection_change(changed, window, cx);
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.buffer.select_left();
        self.finish_selection_change(changed, window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.buffer.select_right();
        self.finish_selection_change(changed, window, cx);
    }

    fn move_to_previous_word(
        &mut self,
        _: &MoveToPreviousWord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.buffer.move_word_left();
        self.finish_selection_change(changed, window, cx);
    }

    fn move_to_next_word(
        &mut self,
        _: &MoveToNextWord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.buffer.move_word_right();
        self.finish_selection_change(changed, window, cx);
    }

    fn select_to_previous_word(
        &mut self,
        _: &SelectToPreviousWordStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.buffer.select_word_left();
        self.finish_selection_change(changed, window, cx);
    }

    fn select_to_next_word(
        &mut self,
        _: &SelectToNextWordEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.buffer.select_word_right();
        self.finish_selection_change(changed, window, cx);
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.buffer.move_home();
        self.finish_selection_change(changed, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.buffer.move_end();
        self.finish_selection_change(changed, window, cx);
    }

    fn select_to_start_of_line(
        &mut self,
        _: &SelectToStartOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.buffer.select_to_start();
        self.finish_selection_change(changed, window, cx);
    }

    fn select_to_end_of_line(
        &mut self,
        _: &SelectToEndOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.buffer.select_to_end();
        self.finish_selection_change(changed, window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.buffer.select_all();
        self.finish_selection_change(changed, window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.buffer.backspace();
        if !changed {
            window.play_system_bell();
        }
        self.finish_text_change(changed, window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.buffer.delete();
        if !changed {
            window.play_system_bell();
        }
        self.finish_text_change(changed, window, cx);
    }

    fn delete_to_beginning_of_line(
        &mut self,
        _: &DeleteToBeginningOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.buffer.delete_to_beginning_of_line();
        self.finish_text_change(changed, window, cx);
    }

    fn delete_to_end_of_line(
        &mut self,
        _: &DeleteToEndOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.buffer.delete_to_end_of_line();
        self.finish_text_change(changed, window, cx);
    }

    fn delete_previous_word(
        &mut self,
        _: &DeleteToPreviousWordStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.buffer.delete_previous_word();
        self.finish_text_change(changed, window, cx);
    }

    fn delete_next_word(
        &mut self,
        _: &DeleteToNextWordEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.buffer.delete_next_word();
        self.finish_text_change(changed, window, cx);
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(selected) = self.buffer.copyable_selection() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_owned()));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selected) = self.buffer.copyable_selection().map(str::to_owned) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(selected));
        let changed = self.buffer.replace_range(None, "");
        self.finish_text_change(changed, window, cx);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .filter(|text| !text.is_empty())
        {
            let changed = self.buffer.replace_range(None, &text);
            self.finish_text_change(changed, window, cx);
        }
    }

    fn undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.buffer.undo();
        self.finish_text_change(changed, window, cx);
    }

    fn redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.buffer.redo();
        self.finish_text_change(changed, window, cx);
    }

    fn enter(&mut self, _: &Enter, _window: &mut Window, cx: &mut Context<Self>) {
        cx.propagate();
        cx.emit(InputEvent::PressEnter {
            secondary: false,
            shift: false,
        });
    }

    fn shift_enter(&mut self, _: &ShiftEnter, _window: &mut Window, cx: &mut Context<Self>) {
        cx.propagate();
        cx.emit(InputEvent::PressEnter {
            secondary: false,
            shift: true,
        });
    }

    fn secondary_enter(
        &mut self,
        _: &SecondaryEnter,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.propagate();
        cx.emit(InputEvent::PressEnter {
            secondary: true,
            shift: false,
        });
    }

    fn escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        if self.buffer.unmark() {
            window.notify_text_input_changed(&self.focus_handle);
            cx.notify();
            return;
        }
        cx.propagate();
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn handle_accessibility_focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
    }

    fn handle_accessibility_set_value(
        &mut self,
        data: Option<&accesskit::ActionData>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(accesskit::ActionData::Value(value)) = data else {
            return;
        };
        let changed = self.buffer.replace_all(value);
        self.scroll_x = px(0.);
        self.finish_text_change(changed, window, cx);
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.buffer.text().is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return self.buffer.text().len();
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.buffer.text().len();
        }
        let x = (position.x - bounds.left() + self.scroll_x).max(px(0.));
        let display_offset = line.closest_index_for_x(x);
        self.buffer.display_to_byte_offset(display_offset)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        window.request_virtual_keyboard();
        let offset = self.index_for_mouse_position(event.position);
        let changed = match event.click_count {
            3.. => {
                self.is_selecting = false;
                self.buffer.select_all()
            }
            2 => {
                self.is_selecting = false;
                let range = self.buffer.word_range_at(offset);
                self.buffer.select_range(range, false)
            }
            _ => {
                self.is_selecting = true;
                if event.modifiers.shift {
                    self.buffer.select_to(offset)
                } else {
                    self.buffer.move_to(offset)
                }
            }
        };
        self.pause_blink(cx);
        if changed {
            window.notify_text_selection_changed(&self.focus_handle);
        }
        cx.notify();
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            let offset = self.index_for_mouse_position(event.position);
            let changed = self.buffer.select_to(offset);
            self.finish_selection_change(changed, window, cx);
        }
    }

    fn range_to_bounds(&self, range: &Range<usize>) -> Option<Bounds<Pixels>> {
        let line = self.last_layout.as_ref()?;
        let bounds = self.last_bounds?;
        let start = self.buffer.byte_to_display_offset(range.start);
        let end = self.buffer.byte_to_display_offset(range.end);
        let x0 = line.x_for_index(start) - self.scroll_x;
        let x1 = line.x_for_index(end) - self.scroll_x;
        Some(Bounds::from_corners(
            point(bounds.left() + x0, bounds.top()),
            point(bounds.left() + x1, bounds.bottom()),
        ))
    }

    fn accessibility_text_runs(&self, window: &Window) -> Option<A11yTextRuns> {
        let accessibility = self.accessibility.as_ref()?;
        if !window.is_a11y_active() || !accessibility.value_exposed() || self.buffer.is_masked() {
            return None;
        }
        let text = self.buffer.text();
        let selection = self.buffer.selection_endpoints();
        let has_layout = self
            .last_layout
            .as_ref()
            .is_some_and(|line| line.text.as_ref() == text)
            && self.last_bounds.is_some();
        A11yTextRuns::capture(text, selection, window.scale_factor(), |bytes| {
            has_layout.then(|| self.range_to_bounds(&bytes)).flatten()
        })
    }
}

impl EntityInputHandler for InputState {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.buffer.range_from_utf16(&range_utf16);
        actual_range.replace(self.buffer.range_to_utf16(&range));
        Some(self.buffer.text()[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.buffer.range_to_utf16(&self.buffer.selected_range()),
            reversed: self.buffer.is_selection_reversed(),
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.buffer.range_from_utf16(&range_utf16);
        let changed = self.buffer.select_range(range, false);
        self.finish_selection_change(changed, window, cx);
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.buffer.len_utf16())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.buffer
            .marked_range()
            .as_ref()
            .map(|range| self.buffer.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.buffer.unmark() {
            window.notify_text_input_changed(&self.focus_handle);
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.buffer.range_from_utf16(r));
        let changed = self.buffer.replace_range(range, new_text);
        self.finish_text_change(changed, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.buffer.range_from_utf16(r));
        let changed = self
            .buffer
            .replace_and_mark(range, new_text, new_selected_range_utf16);
        self.pause_blink(cx);
        window.notify_text_input_changed(&self.focus_handle);
        if changed {
            cx.emit(InputEvent::Change);
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let line = self.last_layout.as_ref()?;
        let display = self.buffer.display_text();
        if line.text.as_ref() != display.as_ref() {
            return None;
        }
        let range = self.buffer.range_from_utf16(&range_utf16);
        let start = self.buffer.byte_to_display_offset(range.start);
        let end = self.buffer.byte_to_display_offset(range.end);
        Some(Bounds::from_corners(
            point(
                bounds.left() + line.x_for_index(start) - self.scroll_x,
                bounds.top(),
            ),
            point(
                bounds.left() + line.x_for_index(end) - self.scroll_x,
                bounds.bottom(),
            ),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, bounds, window, cx)
            .into_iter()
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&point)?;
        let line = self.last_layout.as_ref()?;
        let display = self.buffer.display_text();
        if line.text.as_ref() != display.as_ref() {
            return None;
        }
        let display_idx = line.closest_index_for_x((line_point.x + self.scroll_x).max(px(0.)));
        let utf8_idx = self.buffer.display_to_byte_offset(display_idx);
        Some(self.buffer.offset_to_utf16(utf8_idx))
    }
}

impl Render for InputState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let text_runs = self.accessibility_text_runs(window);
        div()
            .id(EDITOR_ELEMENT_ID)
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .when_some(self.accessibility.as_ref(), |this, accessibility| {
                this.when_some(accessibility.role, |this, role| this.role(role))
                    .when_some(accessibility.label.clone(), |this, label| {
                        this.aria_label(label)
                    })
                    .when_some(accessibility.placeholder.clone(), |this, placeholder| {
                        this.aria_placeholder(placeholder)
                    })
                    .when_some(accessibility.accessibility_id.clone(), |this, id| {
                        this.accessibility_id(id)
                    })
                    .when(
                        accessibility.value_exposed
                            && !self.buffer.is_masked()
                            && window.is_a11y_active(),
                        |this| this.aria_value(self.buffer.text().to_owned()),
                    )
                    .when_some(text_runs, |this, runs| {
                        this.a11y_synthetic_children(move |builder| runs.push(builder))
                    })
                    .on_a11y_action(AccessibleAction::Focus, {
                        let entity = entity.clone();
                        move |_, window, cx| {
                            entity.update(cx, |state, cx| {
                                state.handle_accessibility_focus(window, cx);
                            });
                        }
                    })
                    .on_a11y_action(AccessibleAction::SetValue, {
                        let entity = entity.clone();
                        move |data, window, cx| {
                            entity.update(cx, |state, cx| {
                                state.handle_accessibility_set_value(data, window, cx);
                            });
                        }
                    })
            })
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_to_beginning_of_line))
            .on_action(cx.listener(Self::delete_to_end_of_line))
            .on_action(cx.listener(Self::delete_previous_word))
            .on_action(cx.listener(Self::delete_next_word))
            .on_action(cx.listener(Self::enter))
            .on_action(cx.listener(Self::shift_enter))
            .on_action(cx.listener(Self::secondary_enter))
            .on_action(cx.listener(Self::escape))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::move_to_previous_word))
            .on_action(cx.listener(Self::move_to_next_word))
            .on_action(cx.listener(Self::select_to_previous_word))
            .on_action(cx.listener(Self::select_to_next_word))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_to_start_of_line))
            .on_action(cx.listener(Self::select_to_end_of_line))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::show_character_palette))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .cursor(CursorStyle::IBeam)
            .flex_1()
            .min_h_full()
            .flex()
            .items_center()
            .overflow_x_hidden()
            .child(TextElement { input: entity })
    }
}

#[derive(IntoElement)]
pub struct Input {
    state: Entity<InputState>,
}

impl Input {
    pub fn new(state: &Entity<InputState>) -> Self {
        Self {
            state: state.clone(),
        }
    }
}

impl RenderOnce for Input {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.state
    }
}

fn compute_scroll_x(
    current_scroll: Pixels,
    cursor_x: Pixels,
    line_width: Pixels,
    viewport_width: Pixels,
    caret_width: Pixels,
) -> Pixels {
    if viewport_width <= px(0.) {
        return px(0.);
    }
    let max_scroll = (line_width + caret_width - viewport_width).max(px(0.));
    let mut scroll = current_scroll.clamp(px(0.), max_scroll);
    if cursor_x < scroll {
        scroll = cursor_x;
    } else if cursor_x + caret_width > scroll + viewport_width {
        scroll = cursor_x + caret_width - viewport_width;
    }
    scroll.clamp(px(0.), max_scroll)
}

struct TextElement {
    input: Entity<InputState>,
}

struct PrepaintState {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
    scroll_x: Pixels,
    is_placeholder: bool,
}

impl IntoElement for TextElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let is_empty = input.buffer.text().is_empty();
        let selected_range = input.buffer.selected_range();
        let text_style = window.text_style();
        let fg = if input.style.foreground.a > 0.0 {
            input.style.foreground
        } else {
            text_style.color
        };
        let muted = if input.style.muted_foreground.a > 0.0 {
            input.style.muted_foreground
        } else {
            fg
        };
        let caret_color = if input.style.caret.a > 0.0 {
            input.style.caret
        } else {
            fg
        };
        let selection_color = input.style.selection;

        let (display_text, text_color) = if is_empty {
            (input.placeholder.clone(), muted)
        } else {
            (
                SharedString::from(input.buffer.display_text().into_owned()),
                fg,
            )
        };

        let base_run = TextRun {
            len: display_text.len(),
            font: text_style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };

        let runs = if !is_empty && let Some(marked) = input.buffer.marked_range() {
            let marked_start = input
                .buffer
                .byte_to_display_offset(marked.start)
                .min(display_text.len());
            let marked_end = input
                .buffer
                .byte_to_display_offset(marked.end)
                .min(display_text.len());
            [
                TextRun {
                    len: marked_start,
                    ..base_run.clone()
                },
                TextRun {
                    len: marked_end.saturating_sub(marked_start),
                    underline: Some(UnderlineStyle {
                        color: Some(base_run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..base_run.clone()
                },
                TextRun {
                    len: display_text.len().saturating_sub(marked_end),
                    ..base_run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else if display_text.is_empty() {
            Vec::new()
        } else {
            vec![base_run]
        };

        let font_size = text_style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        let cursor_display = if is_empty {
            0
        } else {
            input
                .buffer
                .byte_to_display_offset(input.buffer.cursor_offset())
        };
        let cursor_x = if is_empty {
            px(0.)
        } else {
            line.x_for_index(cursor_display)
        };
        let scroll_x = if is_empty {
            px(0.)
        } else {
            compute_scroll_x(
                input.scroll_x,
                cursor_x,
                line.width,
                bounds.size.width,
                CURSOR_WIDTH,
            )
        };

        let (selection, cursor) = if !is_empty && !selected_range.is_empty() {
            let start_x = line
                .x_for_index(input.buffer.byte_to_display_offset(selected_range.start))
                - scroll_x;
            let end_x = line.x_for_index(input.buffer.byte_to_display_offset(selected_range.end))
                - scroll_x;
            (
                Some(fill(
                    Bounds::from_corners(
                        point(bounds.left() + start_x, bounds.top()),
                        point(bounds.left() + end_x, bounds.bottom()),
                    ),
                    selection_color,
                )),
                None,
            )
        } else if input.show_cursor(window, cx) {
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(bounds.left() + cursor_x - scroll_x, bounds.top()),
                        size(CURSOR_WIDTH, bounds.size.height),
                    ),
                    caret_color,
                )),
            )
        } else {
            (None, None)
        };

        PrepaintState {
            line: Some(line),
            cursor,
            selection,
            scroll_x,
            is_placeholder: is_empty,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection);
        }
        let line = prepaint.line.take().expect("line shaped in prepaint");
        let _ = line.paint(
            point(bounds.origin.x - prepaint.scroll_x, bounds.origin.y),
            window.line_height(),
            TextAlign::Left,
            None,
            window,
            cx,
        );
        if let Some(cursor) = prepaint.cursor.take() {
            window.paint_quad(cursor);
        }
        self.input.update(cx, |input, _cx| {
            input.last_layout = if prepaint.is_placeholder {
                None
            } else {
                Some(line)
            };
            input.last_bounds = Some(bounds);
            input.scroll_x = prepaint.scroll_x;
        });
    }
}
