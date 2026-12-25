//! The two questions a guest link asks, each in a small window of its own drawn with the
//! kit: whether to connect where the link goes, when the core says to ask, and why a link
//! opened nothing. Every word is the core's; the macOS app's alerts are the model
//! (`apps/macos/Sources/RDXApp/Guest/GuestPrompts.swift`).
//!
//! A prompt is answered once. Return gives the first button's answer whatever has the keyboard,
//! as the default button of the macOS alert does, Escape and the window's close button the
//! last one's, and a click or Space the button's own. For a moment after it shows a prompt
//! takes no key or click, and it never takes a key's auto-repeat ([`crate::chrome::prompt`]),
//! so that a key meant for what was under it does not answer it. The answer is given before
//! the window goes, so that a window it opens is counted before this one stops counting
//! ([`count`]). Prompts are windows of the app's one UI thread, found by their handles;
//! nothing here holds a borrow across a call that sends the window a message or runs the
//! answer.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Once;
use std::time::Instant;

use rdx_app_windows::kit::win::{app_icon, backdrop, Host};
use rdx_app_windows::kit::{
    Action, Align, ButtonSpec, Content, ControlId, ElementRef, KitError, KitEvent, Metrics, Rect,
    Scale, Signal, TabPolicy, TextRole, TextSpec, Tone, Variant,
};
use windows::core::{w, Error, Interface, Result, HSTRING, PCWSTR};
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_SIZE_U};
use windows::Win32::Graphics::Direct2D::{ID2D1HwndRenderTarget, ID2D1RenderTarget};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, InvalidateRect, MonitorFromWindow, ValidateRect, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetSystemMetrics, LoadCursorW,
    RegisterClassExW, SetForegroundWindow, SetWindowPos, ShowWindow, CW_USEDEFAULT, IDC_ARROW,
    SM_CXICON, SM_CXSMICON, SWP_NOMOVE, SWP_NOZORDER, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_APP, WM_CHAR, WM_CLOSE, WM_ERASEBKGND, WM_GETOBJECT, WM_KEYDOWN, WM_KEYUP, WM_MOUSEFIRST,
    WM_MOUSELAST, WM_NCDESTROY, WM_PAINT, WM_SIZE, WM_SYSCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP,
    WNDCLASSEXW, WS_CAPTION, WS_SYSMENU,
};

use super::surface::Renderer;
use crate::chrome::prompt::{takes, Input};
use crate::chrome::words;

const CLASS: PCWSTR = w!("RdxGuestPrompt");
/// The kit's message for the actions a screen reader asked for (`WM_APP + 0x50`).
const WM_KIT_ACTIONS: u32 = WM_APP + 0x50;
/// The window's frame: a caption with its close button, and nothing to resize.
const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0);
/// The content's width, and the space around and between its parts, in DIPs.
const WIDTH: f32 = 380.0;
const PADDING: f32 = 20.0;
const GAP: f32 = 16.0;
const BUTTON_MIN: f32 = 96.0;

thread_local! {
    /// The prompts of this thread, by handle, from when each shows until it is gone.
    static PROMPTS: RefCell<HashMap<isize, Rc<Prompt>>> = RefCell::new(HashMap::new());
    /// What the app is told after a prompt is gone.
    static ON_CLOSED: Cell<Option<fn()>> = const { Cell::new(None) };
}

/// What a prompt gives its answer to: true for its first button.
pub type Answered = Box<dyn FnOnce(bool)>;

/// Asks `question` with the buttons `accept` (the default one) and `cancel`, and gives
/// `answered` true when the person chose `accept`. Where no window can be made, the answer is
/// `cancel`'s, given at once.
pub fn confirm(question: &str, accept: &str, cancel: &str, answered: Answered) {
    open(question, &[accept, cancel], answered);
}

/// Says `sentence`, with the one button Close.
pub fn refuse(sentence: &str) {
    open(sentence, &[words::CLOSE], Box::new(|_| ()));
}

/// How many prompts are open, for the app's lifetime.
pub fn count() -> usize {
    PROMPTS.with(|prompts| prompts.borrow().len())
}

/// What the app is told, on the UI thread, after each prompt is gone.
pub fn set_on_closed(closed: fn()) {
    ON_CLOSED.with(|on_closed| on_closed.set(Some(closed)));
}

/// Closes every prompt with its last button's answer, for the app's end.
pub fn close_all() {
    let prompts: Vec<Rc<Prompt>> =
        PROMPTS.with(|prompts| prompts.borrow().values().cloned().collect());
    for prompt in prompts {
        prompt.answer(false);
    }
}

/// A prompt that could not be made gave its last button's answer as it failed.
fn open(text: &str, titles: &[&str], answered: Answered) {
    if let Ok(prompt) = Prompt::make(text, titles, answered) {
        prompt.show(text);
    }
}

struct Prompt {
    hwnd: HWND,
    host: Host,
    renderer: Renderer,
    target: RefCell<Option<ID2D1HwndRenderTarget>>,
    /// The buttons, the first one the default.
    buttons: Vec<ControlId>,
    answered: RefCell<Option<Answered>>,
    /// When the prompt showed; until then it takes no key or click.
    shown: Cell<Option<Instant>>,
}

/// Gives the last button's answer where a prompt never got to ask.
struct Unasked(Option<Answered>);

impl Drop for Unasked {
    fn drop(&mut self) {
        if let Some(answered) = self.0.take() {
            answered(false);
        }
    }
}

fn register_class() -> Result<()> {
    static ONCE: Once = Once::new();
    let mut result = Ok(());
    ONCE.call_once(|| {
        // SAFETY: a class of this module with this module's procedure.
        result = unsafe {
            GetModuleHandleW(None).and_then(|module| {
                let class = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(window_procedure),
                    hInstance: module.into(),
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    hIcon: app_icon(GetSystemMetrics(SM_CXICON)),
                    hIconSm: app_icon(GetSystemMetrics(SM_CXSMICON)),
                    lpszClassName: CLASS,
                    ..Default::default()
                };
                if RegisterClassExW(&class) == 0 {
                    Err(Error::from_thread())
                } else {
                    Ok(())
                }
            })
        };
    });
    result
}

fn kit_error(error: KitError) -> Error {
    Error::new(E_INVALIDARG, format!("{error:?}"))
}

/// How big `text` is in `role`, wrapped at `within`, in DIPs.
fn measure(
    renderer: &Renderer,
    metrics: &Metrics,
    role: TextRole,
    text: &str,
    within: Option<f32>,
) -> (f32, f32) {
    let style = role.style(metrics);
    let (width, height) = renderer.painter.measure(text, &style, within).unwrap_or((
        text.chars().count() as f32 * style.size * 0.6,
        style.size * 1.4,
    ));
    (width.ceil(), height.ceil())
}

impl Prompt {
    /// The window, hidden, with its text and buttons laid out and sized to them.
    fn make(text: &str, titles: &[&str], answered: Answered) -> Result<Rc<Prompt>> {
        let mut unasked = Unasked(Some(answered));
        register_class()?;
        let title = HSTRING::from("RDX");
        // SAFETY: one window of the class above on this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                CLASS,
                &title,
                STYLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                None,
                None,
                GetModuleHandleW(None).ok().map(Into::into),
                None,
            )?
        };
        match Self::furnish(hwnd, text, titles) {
            Ok((host, renderer, buttons)) => Ok(Rc::new(Prompt {
                hwnd,
                host,
                renderer,
                target: RefCell::new(None),
                buttons,
                answered: RefCell::new(unasked.0.take()),
                shown: Cell::new(None),
            })),
            Err(error) => {
                // SAFETY: the window made above, on its own thread.
                let _ = unsafe { DestroyWindow(hwnd) };
                Err(error)
            }
        }
    }

    fn furnish(
        hwnd: HWND,
        text: &str,
        titles: &[&str],
    ) -> Result<(Host, Renderer, Vec<ControlId>)> {
        let host = Host::new(hwnd, Variant::FollowSystem)?;
        // The caption follows the scheme the question is drawn in.
        let is_dark = host.view(|kit| kit.theme().palette.surface.luminance() < 0.2);
        backdrop::set_dark_frame(hwnd, is_dark);
        let renderer = Renderer::new()?;
        let metrics = host.view(|kit| kit.theme().metrics);
        let inner = WIDTH - 2.0 * PADDING;
        let text_height = measure(&renderer, &metrics, TextRole::Title, text, Some(inner)).1;
        let button_height = metrics.control_height();
        let height = 2.0 * PADDING + text_height + GAP + button_height;
        // SAFETY: a plain query of the window made above.
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        size_window(hwnd, dpi, (WIDTH, height))?;
        let widths: Vec<f32> = titles
            .iter()
            .map(|title| {
                let text = measure(&renderer, &metrics, TextRole::Body, title, None).0;
                (text + 2.0 * Metrics::GAP_GROUP).max(BUTTON_MIN)
            })
            .collect();
        let row: f32 =
            widths.iter().sum::<f32>() + Metrics::GAP_INNER * widths.len().saturating_sub(1) as f32;
        let buttons = host
            .update(|kit| {
                // The window was sized behind the kit's back: it is told its new size here.
                let content = Rect::new(0.0, 0.0, WIDTH, height);
                kit.set_viewport(content);
                kit.set_tab_policy(TabPolicy::Wrap);
                let panel = kit.add_group(kit.root(), text, content)?;
                kit.add_text(
                    panel,
                    TextSpec {
                        text: text.to_owned(),
                        role: TextRole::Title,
                        align: Align::Start,
                        wrap: true,
                        bounds: Rect::new(PADDING, PADDING, inner, text_height),
                    },
                )?;
                // The buttons stand at the right, the default one last, in the accent colour,
                // and Tab goes the same way.
                let y = PADDING + text_height + GAP;
                let mut x = WIDTH - PADDING - row;
                let mut buttons = vec![None; titles.len()];
                for index in (0..titles.len()).rev() {
                    let mut spec = ButtonSpec::new(
                        titles[index],
                        Content::Text(titles[index].to_owned()),
                        Rect::new(x, y, widths[index], button_height),
                    );
                    if index == 0 {
                        spec.tone = Tone::Accent;
                    }
                    buttons[index] = Some(kit.add_button(panel, spec)?);
                    x += widths[index] + Metrics::GAP_INNER;
                }
                Ok(buttons.into_iter().flatten().collect::<Vec<_>>())
            })
            .map_err(kit_error)?;
        Ok((host, renderer, buttons))
    }

    /// Shows the window with the keyboard on its default button, and says its text to a
    /// screen reader.
    fn show(self: Rc<Self>, text: &str) {
        PROMPTS.with(|prompts| {
            prompts
                .borrow_mut()
                .insert(self.hwnd.0 as isize, Rc::clone(&self))
        });
        // SAFETY: this thread's own window; a refusal to take the foreground is the system's.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
        }
        self.shown.set(Some(Instant::now()));
        if let Some(default) = self.buttons.first().copied() {
            self.host.update(|kit| {
                let _ = kit.perform(Action::SetFocus(ElementRef::control(default)));
            });
        }
        self.host.announce(text);
    }

    /// Gives the answer, once, and then closes the window.
    fn answer(&self, is_first: bool) {
        let answered = self.answered.borrow_mut().take();
        let Some(answered) = answered else {
            return;
        };
        answered(is_first);
        // SAFETY: this thread's own window.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }

    /// Whether the prompt takes `input` now.
    fn takes(&self, input: Input) -> bool {
        self.shown.get().is_some_and(|shown| {
            let since = Instant::now().saturating_duration_since(shown);
            takes(
                0,
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX),
                input,
            )
        })
    }

    fn message(&self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let input = input_of(msg, lparam);
        if input != Input::Other && !self.takes(input) {
            return Some(LRESULT(0));
        }
        // Return and Escape answer whatever has the keyboard, before the kit sees them.
        if msg == WM_KEYDOWN {
            let key = wparam.0 as u16;
            if key == VK_RETURN.0 || key == VK_ESCAPE.0 {
                self.answer(key == VK_RETURN.0 && self.buttons.len() > 1);
                return Some(LRESULT(0));
            }
        }
        let handled = self.host.handle_message(msg, wparam, lparam);
        for event in handled.events {
            if let KitEvent::Control {
                id,
                signal: Signal::Invoked,
            } = event
            {
                if let Some(place) = self.buttons.iter().position(|button| *button == id) {
                    self.answer(place == 0 && self.buttons.len() > 1);
                    return Some(LRESULT(0));
                }
            }
        }
        match msg {
            WM_PAINT => {
                self.paint();
                return Some(LRESULT(0));
            }
            WM_ERASEBKGND => return Some(LRESULT(1)),
            WM_SIZE => self.resized(),
            WM_CLOSE => {
                self.answer(false);
                return Some(LRESULT(0));
            }
            WM_NCDESTROY => {
                PROMPTS.with(|prompts| prompts.borrow_mut().remove(&(self.hwnd.0 as isize)));
                if let Some(closed) = ON_CLOSED.with(Cell::get) {
                    closed();
                }
            }
            _ => {}
        }
        handled
            .result
            .filter(|_| matches!(msg, WM_KIT_ACTIONS | WM_GETOBJECT))
    }

    fn resized(&self) {
        if let Some(target) = self.target.borrow().as_ref() {
            let mut client = RECT::default();
            // SAFETY: a rectangle that lives for the call, and this thread's own window.
            if unsafe { GetClientRect(self.hwnd, &mut client) }.is_ok() {
                let width = u32::try_from(client.right - client.left)
                    .unwrap_or(1)
                    .max(1);
                let height = u32::try_from(client.bottom - client.top)
                    .unwrap_or(1)
                    .max(1);
                // SAFETY: resizes this window's own target.
                let _ = unsafe { target.Resize(&D2D_SIZE_U { width, height }) };
            }
        }
        // SAFETY: asks for a repaint of this thread's own window.
        let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
    }

    fn paint(&self) {
        if self.paint_all().is_err() {
            // The target is made again at the next paint.
            *self.target.borrow_mut() = None;
        }
        // SAFETY: tells Windows the whole window is painted.
        let _ = unsafe { ValidateRect(Some(self.hwnd), None) };
    }

    fn paint_all(&self) -> Result<()> {
        if self.target.borrow().is_none() {
            let target = self.renderer.window_target(self.hwnd)?;
            *self.target.borrow_mut() = Some(target);
        }
        let target = self
            .target
            .borrow()
            .clone()
            .ok_or_else(|| Error::from(E_FAIL))?;
        let render: ID2D1RenderTarget = target.cast()?;
        let surface = self.host.view(|kit| kit.theme().palette.surface);
        // SAFETY: a begin, clear, paint and end on a live target of this window.
        unsafe {
            render.BeginDraw();
            render.Clear(Some(&D2D1_COLOR_F {
                r: f32::from(surface.r) / 255.0,
                g: f32::from(surface.g) / 255.0,
                b: f32::from(surface.b) / 255.0,
                a: 1.0,
            }));
            let painted = self.host.paint(&self.renderer.painter, &render);
            let ended = render.EndDraw(None, None);
            painted.and(ended)
        }
    }
}

/// What `msg` is to the rule of when a prompt takes input.
fn input_of(msg: u32, lparam: LPARAM) -> Input {
    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_CHAR | WM_SYSCHAR => Input::Press { lparam: lparam.0 },
        WM_KEYUP | WM_SYSKEYUP => Input::Release,
        WM_MOUSEFIRST..=WM_MOUSELAST => Input::Pointer,
        _ => Input::Other,
    }
}

/// Sizes `hwnd` so that its client area is `content` DIPs at `dpi`, in the middle of the
/// work area of the monitor it is on.
fn size_window(hwnd: HWND, dpi: u32, content: (f32, f32)) -> Result<()> {
    let scale = Scale::from_dpi(dpi);
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: scale.px(content.0),
        bottom: scale.px(content.1),
    };
    let mut monitor = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: a rectangle and a struct that says its size, which live for the calls, and the
    // window made by this thread.
    unsafe {
        AdjustWindowRectExForDpi(&mut frame, STYLE, false, WINDOW_EX_STYLE(0), dpi)?;
        let (width, height) = (frame.right - frame.left, frame.bottom - frame.top);
        let is_known = GetMonitorInfoW(
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
            &mut monitor,
        )
        .as_bool();
        let work = monitor.rcWork;
        let (x, y) = if is_known {
            (
                work.left + (work.right - work.left - width) / 2,
                work.top + (work.bottom - work.top - height) / 3,
            )
        } else {
            (frame.left, frame.top)
        };
        let keep_place = if is_known {
            SWP_NOZORDER
        } else {
            SWP_NOZORDER | SWP_NOMOVE
        };
        SetWindowPos(hwnd, None, x, y, width, height, keep_place)
    }
}

unsafe extern "system" fn window_procedure(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let prompt = PROMPTS.with(|prompts| prompts.borrow().get(&(hwnd.0 as isize)).cloned());
    if let Some(prompt) = prompt {
        let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            prompt.message(msg, wparam, lparam)
        }));
        match handled {
            Ok(Some(result)) => return result,
            Ok(None) => {}
            Err(_) => std::process::exit(101),
        }
    }
    // SAFETY: the default handling of this window's own message.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests;
