//! The caption bar of a window that shows one application's window: the window has no caption
//! of its own in that look, and this bar is it, hidden until the pointer reaches the top edge
//! of the picture. It shows the application's icon and title and the Minimize, Maximize or
//! Restore, and Close buttons drawn like Windows 11's, so that the window can still be
//! minimised, maximised and closed with the pointer.
//!
//! It is a window of its own, owned by the session window like the tab ([`super::app_tab`]) so
//! that it can stand over the picture, and never takes the keyboard or activates. It decides
//! nothing: a press is posted to the session window as [`WM_APP_CAPTION`] with a
//! [`CaptionCommand`], and the session window carries it out. When the bar shows, and where,
//! is [`crate::window::app_stream`]'s; the session window looks at the pointer for it.
//!
//! Its colours follow the system's light or dark apps, or its high-contrast colours. A screen
//! reader finds the bar as a window named with the title and the three buttons as its
//! children, named with the core's words, each of which presses.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::size_of;
use std::rc::Rc;
use std::sync::Once;

use windows::core::{w, Error, Result, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontIndirectW,
    CreateRoundRectRgn, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect,
    GetTextFaceW, InvalidateRect, ScreenToClient, SelectObject, SetBkMode, SetTextColor,
    SetWindowRgn, CLEARTYPE_QUALITY, DEFAULT_CHARSET, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, HDC, HFONT, HGDIOBJ, LOGFONTW, PAINTSTRUCT, SRCCOPY,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetSystemMetricsForDpi, SystemParametersInfoForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DrawIconEx, GetClassLongPtrW, GetClientRect,
    GetWindow, GetWindowLongPtrW, IsWindowVisible, LoadCursorW, PostMessageW, RegisterClassExW,
    SendMessageW, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, CREATESTRUCTW,
    CS_DBLCLKS, DI_NORMAL, GCLP_HICONSM, GWLP_USERDATA, GW_OWNER, HICON, HTCLIENT, HTTRANSPARENT,
    ICON_BIG, ICON_SMALL, IDC_ARROW, MA_NOACTIVATE, NONCLIENTMETRICSW, OBJID_CLIENT, SM_CXSMICON,
    SPI_GETNONCLIENTMETRICS, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_APP, WM_CAPTURECHANGED, WM_ERASEBKGND, WM_GETICON,
    WM_GETOBJECT, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
    WM_NCCREATE, WM_NCDESTROY, WM_NCHITTEST, WM_PAINT, WM_SETTINGCHANGE, WM_SYSCOLORCHANGE,
    WM_THEMECHANGED, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};

use rdx_app_windows::kit::win::system_appearance;
use rdx_app_windows::kit::{Rgba, Scheme};

mod access;

use crate::window::app_stream::{
    caption_button_span, caption_glyph, caption_hit, pixels_of, Area, CaptionButton, CaptionHit,
    Points, TitleBarPress, CAPTION_BUTTONS,
};
use access::accessible_answer;

/// A press on the bar: posted to the session window that owns it, with a [`CaptionCommand`]
/// as `wparam`.
pub(super) const WM_APP_CAPTION: u32 = WM_APP + 0x41;

const CLASS: PCWSTR = w!("RdxAppStreamCaption");
/// `WM_MOUSELEAVE`, which the `windows` crate does not carry in the modules this crate uses.
const WM_MOUSELEAVE: u32 = 0x02A3;
/// The icon faces tried for the buttons' glyphs, best first. Windows 11 has the first.
const ICON_FACES: [&str; 2] = ["Segoe Fluent Icons", "Segoe MDL2 Assets"];
/// The glyphs' size and the corners' radius, in points: Windows 11's.
const GLYPH_POINTS: i32 = 10;
const CORNER_POINTS: f64 = 8.0;
/// The space left of the icon, and between the icon and the title, in points.
const MARGIN_POINTS: i32 = 12;
const GAP_POINTS: i32 = 8;

/// What a press on the bar asks of the session window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CaptionCommand {
    Minimize,
    ToggleMaximize,
    Close,
    /// Move the window: a press on the empty bar, as on a caption.
    Drag,
}

impl CaptionCommand {
    const ALL: [Self; 4] = [
        Self::Minimize,
        Self::ToggleMaximize,
        Self::Close,
        Self::Drag,
    ];

    fn code(self) -> usize {
        self as usize
    }

    pub(super) fn from_code(code: usize) -> Option<Self> {
        Self::ALL.into_iter().find(|command| command.code() == code)
    }

    fn of_button(button: CaptionButton) -> Self {
        match button {
            CaptionButton::Minimize => Self::Minimize,
            CaptionButton::Maximize => Self::ToggleMaximize,
            CaptionButton::Close => Self::Close,
        }
    }
}

/// What the buttons are called, in the core's words.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct CaptionWords {
    pub minimize: &'static str,
    pub maximize: &'static str,
    pub restore: &'static str,
    pub close: &'static str,
    /// What pressing a button does, as a screen reader says it.
    pub press: &'static str,
}

/// What the bar shows now.
pub(super) struct CaptionView<'a> {
    /// Where it stands on the screen, in pixels.
    pub place: Area,
    pub dpi: u32,
    /// The top pixels of the bar that belong to the window's resize border.
    pub through: i32,
    pub is_maximised: bool,
    pub title: &'a str,
    pub words: CaptionWords,
}

/// The bar of one session window, made the first time it shows.
#[derive(Default)]
pub(super) struct AppCaption {
    bar: RefCell<Option<Bar>>,
    place: Cell<Option<(Area, i32)>>,
}

#[derive(Clone)]
struct Bar {
    hwnd: HWND,
    state: Rc<BarState>,
}

impl AppCaption {
    /// Shows the bar of `owner` as `view` says, making it the first time. Whether it came up
    /// or moved, which is when what stands over it must be raised again.
    pub(super) fn show(&self, owner: HWND, view: &CaptionView) -> Result<bool> {
        let existing = self.bar.borrow().clone();
        let bar = match existing {
            Some(bar) => bar,
            None => {
                let bar = make_bar(owner)?;
                self.bar.replace(Some(bar.clone()));
                bar
            }
        };
        let mut changed = false;
        let corner = if view.is_maximised {
            0
        } else {
            let radius = pixels_of(
                Points {
                    width: CORNER_POINTS,
                    height: CORNER_POINTS,
                },
                view.dpi,
            );
            i32::try_from(radius.width).unwrap_or(0)
        };
        if bar.state.take_view(view) {
            // SAFETY: the bar of this thread, and a string that lives for the call.
            unsafe {
                let _ = SetWindowTextW(bar.hwnd, &HSTRING::from(view.title));
                let _ = InvalidateRect(Some(bar.hwnd), None, false);
            }
        }
        if self.place.get() != Some((view.place, corner)) {
            self.place.set(Some((view.place, corner)));
            stand(bar.hwnd, view.place, corner);
            changed = true;
        }
        // SAFETY: the bar of this thread; it shows without taking the keyboard.
        unsafe {
            if !IsWindowVisible(bar.hwnd).as_bool() {
                let _ = ShowWindow(bar.hwnd, SW_SHOWNOACTIVATE);
                changed = true;
            }
        }
        Ok(changed)
    }

    pub(super) fn hide(&self) {
        let Some(bar) = self.bar.borrow().clone() else {
            return;
        };
        // Hidden whatever `IsWindowVisible` says: it is false while the owner is minimised, and
        // a bar left shown by then would flash on the restore.
        // SAFETY: the bar of this thread.
        unsafe {
            bar.state.clear_pointer();
            if GetCapture() == bar.hwnd {
                let _ = ReleaseCapture();
            }
            let _ = ShowWindow(bar.hwnd, SW_HIDE);
        }
    }

    /// A press on one of the buttons is held: the bar stays while it is.
    pub(super) fn has_press(&self) -> bool {
        self.bar
            .borrow()
            .as_ref()
            .is_some_and(|bar| bar.state.pressed.get().is_some())
    }

    /// The bar goes for good: the window stopped showing an application's window.
    pub(super) fn destroy(&self) {
        self.place.set(None);
        let bar = self.bar.take();
        if let Some(bar) = bar {
            // SAFETY: the bar this thread made, destroyed once.
            let _ = unsafe { DestroyWindow(bar.hwnd) };
        }
    }
}

/// What the bar's window procedure reads and changes of it.
#[derive(Default)]
struct BarState {
    dpi: Cell<u32>,
    through: Cell<i32>,
    is_maximised: Cell<bool>,
    title: RefCell<String>,
    words: Cell<CaptionWords>,
    hot: Cell<Option<CaptionButton>>,
    pressed: Cell<Option<CaptionButton>>,
    is_tracking_leave: Cell<bool>,
    /// Whether the bar's window exists: an accessible object a client kept outlives it.
    is_alive: Cell<bool>,
    /// A press on the empty bar that is not yet a drag.
    title_press: Cell<Option<TitleBarPress>>,
}

impl BarState {
    /// Takes what the bar shows from `view`: whether that changes how the bar looks.
    fn take_view(&self, view: &CaptionView) -> bool {
        // Every part is taken, so none of these is `||`: it would stop at the first change.
        let is_new = [
            self.dpi.replace(view.dpi) != view.dpi,
            self.through.replace(view.through) != view.through,
            self.is_maximised.replace(view.is_maximised) != view.is_maximised,
            self.words.replace(view.words) != view.words,
            *self.title.borrow() != view.title,
        ]
        .contains(&true);
        if is_new {
            view.title.clone_into(&mut self.title.borrow_mut());
        }
        is_new
    }

    fn clear_pointer(&self) {
        self.hot.set(None);
        self.pressed.set(None);
        self.title_press.set(None);
    }

    fn name_of(&self, button: CaptionButton) -> &'static str {
        let words = self.words.get();
        match button {
            CaptionButton::Minimize => words.minimize,
            CaptionButton::Maximize if self.is_maximised.get() => words.restore,
            CaptionButton::Maximize => words.maximize,
            CaptionButton::Close => words.close,
        }
    }
}

fn register_class() -> Result<()> {
    static ONCE: Once = Once::new();
    let mut result = Ok(());
    ONCE.call_once(|| {
        // SAFETY: a class of this module with this module's procedure, and the system's hand.
        result = unsafe {
            GetModuleHandleW(None).and_then(|module| {
                let class = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    style: CS_DBLCLKS,
                    lpfnWndProc: Some(bar_procedure),
                    hInstance: module.into(),
                    hCursor: LoadCursorW(None, IDC_ARROW)?,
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

/// A hidden bar owned by `owner`: a popup that never activates and keeps out of the taskbar
/// and Alt+Tab.
fn make_bar(owner: HWND) -> Result<Bar> {
    register_class()?;
    let state = Rc::new(BarState::default());
    let for_window = Rc::as_ptr(&state);
    // SAFETY: one window of the class above, owned by this thread's window. The pointer passed
    // along stays valid for the call, as `state` lives past it; `WM_NCCREATE` takes the
    // window's own reference from it, which `WM_NCDESTROY` gives back.
    let made = unsafe {
        GetModuleHandleW(None).and_then(|module| {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                CLASS,
                &HSTRING::new(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                Some(owner),
                None,
                Some(module.into()),
                Some(for_window.cast::<c_void>()),
            )
        })
    };
    match made {
        Ok(hwnd) => Ok(Bar { hwnd, state }),
        Err(error) => Err(error),
    }
}

/// Moves the bar to `place`, with its top corners rounded `corner` pixels like the window's
/// under it (none where the window is maximised).
fn stand(hwnd: HWND, place: Area, corner: i32) {
    let width = place.right - place.left;
    let height = place.bottom - place.top;
    // SAFETY: the bar of this thread; the region passes to the system with the call.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            place.left,
            place.top,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        if corner == 0 {
            let _ = SetWindowRgn(hwnd, None, true);
            return;
        }
        // Taller than the bar, so that only its top corners are cut.
        let region =
            CreateRoundRectRgn(0, 0, width + 1, height + corner + 1, 2 * corner, 2 * corner);
        if SetWindowRgn(hwnd, Some(region), true) == 0 {
            let _ = DeleteObject(HGDIOBJ(region.0));
        }
    }
}

/// The bar's colours for one state of a button.
#[derive(Clone, Copy)]
struct Look {
    fill: Rgba,
    glyph: Rgba,
}

/// The bar's face and text, and the looks of its buttons, in the system's colours for apps.
#[derive(Clone, Copy)]
struct Colours {
    face: Rgba,
    text: Rgba,
    hover: Look,
    pressed: Look,
    close_hover: Look,
    close_pressed: Look,
}

const CLOSE_RED: Rgba = Rgba::rgb(0xC4, 0x2B, 0x1C);

fn colours() -> Colours {
    let appearance = system_appearance();
    if let Some(contrast) = appearance.high_contrast {
        let selected = Look {
            fill: contrast.highlight,
            glyph: contrast.highlight_text,
        };
        return Colours {
            face: contrast.button_face,
            text: contrast.button_text,
            hover: selected,
            pressed: selected,
            close_hover: selected,
            close_pressed: selected,
        };
    }
    let (face, text, wash) = match appearance.scheme {
        Scheme::Dark => (Rgba::rgb(0x2B, 0x2B, 0x2B), Rgba::WHITE, Rgba::WHITE),
        Scheme::Light => (
            Rgba::rgb(0xF3, 0xF3, 0xF3),
            Rgba::rgb(0x1A, 0x1A, 0x1A),
            Rgba::BLACK,
        ),
    };
    let on_face = |fill| Look { fill, glyph: text };
    Colours {
        face,
        text,
        hover: on_face(face.mix(wash, 0.07)),
        pressed: on_face(face.mix(wash, 0.04)),
        close_hover: Look {
            fill: CLOSE_RED,
            glyph: Rgba::WHITE,
        },
        close_pressed: Look {
            fill: CLOSE_RED.mix(face, 0.1),
            glyph: Rgba::WHITE,
        },
    }
}

fn colorref(colour: Rgba) -> COLORREF {
    COLORREF(u32::from(colour.r) | u32::from(colour.g) << 8 | u32::from(colour.b) << 16)
}

fn scaled(points: i32, dpi: u32) -> i32 {
    i32::try_from(i64::from(points) * i64::from(dpi) / 96).unwrap_or(points)
}

/// A `LOGFONTW` of `face` and `height` pixels (negative for a character height).
fn font_of(face: &str, height: i32) -> HFONT {
    let mut font = LOGFONTW {
        lfHeight: height,
        lfCharSet: DEFAULT_CHARSET,
        lfQuality: CLEARTYPE_QUALITY,
        ..Default::default()
    };
    for (slot, unit) in font.lfFaceName.iter_mut().zip(face.encode_utf16()) {
        *slot = unit;
    }
    // SAFETY: a LOGFONTW that lives for the call.
    unsafe { CreateFontIndirectW(&font) }
}

/// The font of the first of [`ICON_FACES`] this computer has: GDI gives another face for one
/// it lacks, which `GetTextFaceW` shows.
fn icon_font(dc: HDC, height: i32) -> HFONT {
    for face in ICON_FACES {
        let font = font_of(face, height);
        let mut named = [0u16; 32];
        // SAFETY: a font made above, selected and put back, and a buffer that lives for the call.
        let length = unsafe {
            let before = SelectObject(dc, HGDIOBJ(font.0));
            let length = GetTextFaceW(dc, Some(&mut named));
            SelectObject(dc, before);
            usize::try_from(length).unwrap_or(0).saturating_sub(1)
        };
        if String::from_utf16_lossy(&named[..length.min(named.len())]).eq_ignore_ascii_case(face) {
            return font;
        }
        // SAFETY: the font made above, which nothing selects now.
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
    }
    font_of(ICON_FACES[1], height)
}

/// The system's caption font at `dpi`.
fn title_font(dpi: u32) -> Option<HFONT> {
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: `metrics` is a live local whose size is set, as the query requires.
    let is_read = unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some(std::ptr::from_mut(&mut metrics).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0).0,
            dpi,
        )
    }
    .is_ok();
    // SAFETY: a LOGFONTW that lives for the call.
    is_read.then(|| unsafe { CreateFontIndirectW(&metrics.lfCaptionFont) })
}

/// The icon the owner shows, or the class's small one.
fn owner_icon(owner: HWND, dpi: u32) -> Option<HICON> {
    // SAFETY: this thread's own window answers at once; the icon is the system's to keep.
    unsafe {
        for kind in [ICON_SMALL, ICON_BIG] {
            let icon = SendMessageW(
                owner,
                WM_GETICON,
                Some(WPARAM(kind as usize)),
                Some(LPARAM(dpi as isize)),
            );
            if icon.0 != 0 {
                return Some(HICON(icon.0 as *mut c_void));
            }
        }
        let class_icon = GetClassLongPtrW(owner, GCLP_HICONSM);
        (class_icon != 0).then_some(HICON(class_icon as *mut c_void))
    }
}

fn rect_of(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

fn fill(dc: HDC, rect: &RECT, colour: Rgba) {
    // SAFETY: a brush made and deleted here, and a rectangle that lives for the call.
    unsafe {
        let brush = CreateSolidBrush(colorref(colour));
        let _ = FillRect(dc, rect, brush);
        let _ = DeleteObject(HGDIOBJ(brush.0));
    }
}

fn draw_text(
    dc: HDC,
    text: &[u16],
    rect: &mut RECT,
    format: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
) {
    let mut text = text.to_vec();
    // SAFETY: a buffer and a rectangle that live for the call.
    unsafe {
        DrawTextW(
            dc,
            &mut text,
            rect,
            format | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        )
    };
}

impl BarState {
    fn look_of(&self, button: CaptionButton, colours: &Colours) -> Option<Look> {
        let is_hot = self.hot.get() == Some(button);
        let is_pressed = self.pressed.get() == Some(button);
        let is_close = button == CaptionButton::Close;
        match (
            is_pressed && is_hot,
            is_hot && self.pressed.get().is_none(),
            is_close,
        ) {
            (true, _, true) => Some(colours.close_pressed),
            (true, _, false) => Some(colours.pressed),
            (_, true, true) => Some(colours.close_hover),
            (_, true, false) => Some(colours.hover),
            _ => None,
        }
    }

    /// The face, the icon and title, and the buttons, on `dc` for a bar `width` by `height`.
    fn draw(&self, hwnd: HWND, dc: HDC, width: i32, height: i32) {
        let colours = colours();
        let dpi = self.dpi.get().max(96);
        fill(dc, &rect_of(0, 0, width, height), colours.face);
        // SAFETY: a plain mode change on a context of this thread.
        unsafe { SetBkMode(dc, TRANSPARENT) };
        let owner = unsafe { GetWindow(hwnd, GW_OWNER) }.ok();
        let first_button = caption_button_span(CaptionButton::Minimize, width, dpi).0;
        let mut text_left = scaled(MARGIN_POINTS, dpi);
        if let Some(icon) = owner.and_then(|owner| owner_icon(owner, dpi)) {
            // SAFETY: plain queries and a draw of an icon the system owns.
            unsafe {
                let side = GetSystemMetricsForDpi(SM_CXSMICON, dpi);
                let _ = DrawIconEx(
                    dc,
                    text_left,
                    (height - side) / 2,
                    icon,
                    side,
                    side,
                    0,
                    None,
                    DI_NORMAL,
                );
                text_left += side + scaled(GAP_POINTS, dpi);
            }
        }
        if let Some(font) = title_font(dpi) {
            // SAFETY: a font made here, selected and put back before it is deleted.
            unsafe {
                let before = SelectObject(dc, HGDIOBJ(font.0));
                SetTextColor(dc, colorref(colours.text));
                let title: Vec<u16> = self.title.borrow().encode_utf16().collect();
                let mut rect = rect_of(
                    text_left,
                    0,
                    (first_button - scaled(GAP_POINTS, dpi)).max(text_left),
                    height,
                );
                draw_text(dc, &title, &mut rect, DT_LEFT | DT_END_ELLIPSIS);
                SelectObject(dc, before);
                let _ = DeleteObject(HGDIOBJ(font.0));
            }
        }
        let font = icon_font(dc, -scaled(GLYPH_POINTS, dpi));
        // SAFETY: a font made here, selected and put back before it is deleted.
        unsafe {
            let before = SelectObject(dc, HGDIOBJ(font.0));
            for button in CAPTION_BUTTONS {
                let (left, right) = caption_button_span(button, width, dpi);
                let mut rect = rect_of(left, 0, right, height);
                let look = self.look_of(button, &colours);
                if let Some(look) = look {
                    fill(dc, &rect, look.fill);
                }
                let glyph = caption_glyph(button, self.is_maximised.get());
                let mut unit = [0u16; 2];
                let glyph = glyph.encode_utf16(&mut unit);
                SetTextColor(dc, colorref(look.map_or(colours.text, |look| look.glyph)));
                draw_text(dc, glyph, &mut rect, DT_CENTER);
            }
            SelectObject(dc, before);
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
    }

    /// The bar, drawn off screen and then in one step, so that a button changing does not flicker.
    fn paint(&self, hwnd: HWND) {
        let mut paint = PAINTSTRUCT::default();
        let mut client = RECT::default();
        // SAFETY: a paint of this thread's bar, ended below; every object made is deleted.
        unsafe {
            let dc = BeginPaint(hwnd, &mut paint);
            if GetClientRect(hwnd, &mut client).is_ok() {
                let (width, height) = (client.right, client.bottom);
                let memory = CreateCompatibleDC(Some(dc));
                let bitmap = CreateCompatibleBitmap(dc, width, height);
                let before = SelectObject(memory, HGDIOBJ(bitmap.0));
                self.draw(hwnd, memory, width, height);
                let _ = BitBlt(dc, 0, 0, width, height, Some(memory), 0, 0, SRCCOPY);
                SelectObject(memory, before);
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                let _ = DeleteDC(memory);
            }
            let _ = EndPaint(hwnd, &paint);
        }
    }

    fn hit(&self, hwnd: HWND, at: (i32, i32)) -> CaptionHit {
        let mut client = RECT::default();
        // SAFETY: a rectangle that lives for the call; this thread's own window.
        let width = if unsafe { GetClientRect(hwnd, &mut client) }.is_ok() {
            client.right
        } else {
            0
        };
        // The pointer far below the bar, as a press that was taken can be, is on no button.
        if at.1 >= client.bottom {
            return CaptionHit::Title;
        }
        caption_hit(at, width, self.dpi.get().max(96), self.through.get())
    }

    fn set_hot(&self, hwnd: HWND, hot: Option<CaptionButton>) {
        if self.hot.replace(hot) != hot {
            // SAFETY: this thread's own window.
            let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
        }
        if hot.is_some() && !self.is_tracking_leave.replace(true) {
            let mut request = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            // SAFETY: a request with its size set, for this thread's own window.
            if unsafe { TrackMouseEvent(&mut request) }.is_err() {
                self.is_tracking_leave.set(false);
            }
        }
    }

    fn press(&self, hwnd: HWND, at: (i32, i32), is_double: bool) {
        match self.hit(hwnd, at) {
            CaptionHit::Button(button) => {
                self.pressed.set(Some(button));
                self.hot.set(Some(button));
                // SAFETY: this thread's own window takes the pointer for the press.
                unsafe {
                    SetCapture(hwnd);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            CaptionHit::Title if is_double => post(hwnd, CaptionCommand::ToggleMaximize),
            CaptionHit::Title => {
                self.title_press.set(Some(TitleBarPress::new(at)));
                // SAFETY: this thread's own window takes the pointer for the press.
                unsafe { SetCapture(hwnd) };
            }
            CaptionHit::Through => {}
        }
    }

    /// The pointer is at `at` while the button may be down on the empty bar: a press that has
    /// travelled far enough becomes a drag of the window.
    fn travel(&self, hwnd: HWND, at: (i32, i32)) {
        let Some(mut press) = self.title_press.get() else {
            return;
        };
        if press.moved(at, self.dpi.get().max(96)) {
            self.title_press.set(None);
            // SAFETY: lets go of the capture the press took, so the move can take the pointer.
            let _ = unsafe { ReleaseCapture() };
            post(hwnd, CaptionCommand::Drag);
        } else {
            self.title_press.set(Some(press));
        }
    }

    fn release(&self, hwnd: HWND, at: (i32, i32)) {
        if self.title_press.take().is_some() {
            // SAFETY: lets go of the capture the press took; a click does nothing.
            let _ = unsafe { ReleaseCapture() };
            return;
        }
        let Some(pressed) = self.pressed.take() else {
            return;
        };
        // SAFETY: lets go of the capture the press took, then draws the button as it is now.
        unsafe {
            let _ = ReleaseCapture();
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        if self.hit(hwnd, at) == CaptionHit::Button(pressed) {
            post(hwnd, CaptionCommand::of_button(pressed));
        }
    }
}

fn post(hwnd: HWND, command: CaptionCommand) {
    // SAFETY: posting returns at once, and an owner that is gone refuses.
    unsafe {
        if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
            let _ = PostMessageW(
                Some(owner),
                WM_APP_CAPTION,
                WPARAM(command.code()),
                LPARAM(0),
            );
        }
    }
}

fn client_point(lparam: LPARAM) -> (i32, i32) {
    (
        i32::from(lparam.0 as u16 as i16),
        i32::from((lparam.0 >> 16) as u16 as i16),
    )
}

/// The state the bar's window carries, while it has any.
///
/// # Safety
/// `hwnd` is a bar this module made: its user data is the state's pointer, or null before
/// `WM_NCCREATE` and after `WM_NCDESTROY`.
unsafe fn state_of<'a>(hwnd: HWND) -> Option<&'a BarState> {
    // SAFETY: as the caller says; the reference lives only for one message.
    unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const BarState).as_ref() }
}

/// A reference to the state the bar's window carries, for an object that outlives a message.
///
/// # Safety
/// As [`state_of`].
unsafe fn state_rc(hwnd: HWND) -> Option<Rc<BarState>> {
    let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const BarState;
    if pointer.is_null() {
        return None;
    }
    // SAFETY: the pointer is one of the window's own references (`make_bar`), so the state is
    // alive, and taking another reference leaves that one as it was.
    unsafe {
        Rc::increment_strong_count(pointer);
        Some(Rc::from_raw(pointer))
    }
}

unsafe extern "system" fn bar_procedure(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            // SAFETY: for this message `lparam` points to the creation data, whose parameter
            // is the state `make_bar` passed.
            unsafe {
                let create = &*(lparam.0 as *const CREATESTRUCTW);
                let state = create.lpCreateParams.cast::<BarState>();
                // The window's own reference, given back by `WM_NCDESTROY`; a failed creation
                // after this message still reaches `WM_NCDESTROY`, so it is never dropped twice.
                Rc::increment_strong_count(state);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
                (*state).is_alive.set(true);
            }
        }
        WM_NCDESTROY => {
            // SAFETY: the one reference the window kept, given back once.
            unsafe {
                let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const BarState;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                if !state.is_null() {
                    (*state).is_alive.set(false);
                    drop(Rc::from_raw(state));
                }
            }
        }
        _ => {}
    }
    // SAFETY: a bar of this module, on this thread.
    let Some(state) = (unsafe { state_of(hwnd) }) else {
        // SAFETY: the default handling of this window's own message.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => {
            let mut at = POINT {
                x: i32::from(lparam.0 as u16 as i16),
                y: i32::from((lparam.0 >> 16) as u16 as i16),
            };
            // SAFETY: a point that lives for the call; this thread's own window.
            if unsafe { ScreenToClient(hwnd, &mut at) }.as_bool()
                && state.hit(hwnd, (at.x, at.y)) == CaptionHit::Through
            {
                return LRESULT(HTTRANSPARENT as isize);
            }
            return LRESULT(HTCLIENT as isize);
        }
        WM_MOUSEMOVE => {
            let hot = match state.hit(hwnd, client_point(lparam)) {
                CaptionHit::Button(button) => Some(button),
                _ => None,
            };
            state.set_hot(hwnd, hot);
            state.travel(hwnd, client_point(lparam));
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            state.is_tracking_leave.set(false);
            state.set_hot(hwnd, None);
            return LRESULT(0);
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            state.press(hwnd, client_point(lparam), msg == WM_LBUTTONDBLCLK);
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            state.release(hwnd, client_point(lparam));
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            state.pressed.set(None);
            state.title_press.set(None);
            // SAFETY: this thread's own window is painted again without the press.
            let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
        }
        WM_GETOBJECT if lparam.0 as i32 == OBJID_CLIENT.0 => {
            if let Some(answer) = accessible_answer(hwnd, wparam) {
                return answer;
            }
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            state.paint(hwnd);
            return LRESULT(0);
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
            // SAFETY: this thread's own window is painted again in the colours now set.
            let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
        }
        _ => {}
    }
    // SAFETY: the default handling of this window's own message.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
