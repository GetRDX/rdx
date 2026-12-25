//! The notice a Linux host shows on its own X11 screen while that screen is viewed through RDX,
//! as RDX Host's panel does on a Mac and the host's window does on Windows. Its words come from
//! the host (`rdx_words::viewing`), so this crate draws them and says nothing of its own.
//!
//! An override-redirect window at the top of the primary monitor, raised above other windows
//! on every turn, drawn with the server's core font. Minimize turns it into a pill that opens
//! it again when clicked; Disconnect, where the host offers it, is picked up by the host's
//! loop. The window lives on a thread of its own with its own connection, opened only once
//! someone views the screen, so the host's loop never waits on the X server for it.
//!
//! Unlike the Mac and Windows notices, the viewer sees this one too: the host captures the
//! root window's pixels (`GetImage`), and X11 has no way to leave one window out of them
//! that a capture without a compositor of its own could use. What lies under the notice was
//! never drawn, so it cannot be painted back either.

use crate::connection::connect_display;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Rectangle,
    StackMode, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// What the notice says while the screen is viewed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoticeText {
    pub title: String,
    pub detail: String,
    pub pill: String,
    pub minimize: String,
    /// The Disconnect button's word, for a viewer the host can end from the notice.
    pub disconnect: Option<String>,
}

/// The notice, from the host's loop's side.
pub struct ViewingNotice {
    updates: Option<mpsc::Sender<Option<NoticeText>>>,
    said: Option<NoticeText>,
    disconnect: Arc<AtomicBool>,
}

impl ViewingNotice {
    /// Starts the notice's thread for `display` (as `DISPLAY` names it), which shows nothing
    /// until someone views the screen. A notice whose thread could not start shows nothing.
    pub fn start(display: String) -> Self {
        let (updates, received) = mpsc::channel();
        let disconnect = Arc::new(AtomicBool::new(false));
        let asked = Arc::clone(&disconnect);
        let started = std::thread::Builder::new()
            .name("rdx-viewing-notice".into())
            .spawn(move || run(&display, &received, &asked))
            .is_ok();
        Self {
            updates: started.then_some(updates),
            said: None,
            disconnect,
        }
    }

    /// Whether the notice's thread is running.
    pub fn is_running(&self) -> bool {
        self.updates.is_some()
    }

    /// Shows the notice with `text`, or closes it for none.
    pub fn show(&mut self, text: Option<NoticeText>) {
        if text == self.said {
            return;
        }
        if text.is_none() {
            // A Disconnect chosen as the session ended has nothing left to end.
            self.disconnect.store(false, Ordering::Release);
        }
        self.said.clone_from(&text);
        if let Some(updates) = &self.updates {
            let _ = updates.send(text);
        }
    }

    /// Whether the person chose Disconnect since this was last asked.
    pub fn take_disconnect(&self) -> bool {
        self.disconnect.swap(false, Ordering::AcqRel)
    }
}

/// How long the thread waits for the host's word while the window is up: how soon it is
/// raised again and answers a click.
const TURN: Duration = Duration::from_millis(50);
/// How long it waits between attempts to reach the X server.
const RECONNECT: Duration = Duration::from_secs(5);
const CONNECT_WITHIN: Duration = Duration::from_secs(2);

fn run(display: &str, received: &mpsc::Receiver<Option<NoticeText>>, disconnect: &AtomicBool) {
    let mut text: Option<NoticeText> = None;
    let mut window: Option<Window> = None;
    let mut is_minimized = false;
    let mut next_connect = Instant::now();
    loop {
        let wait = if window.is_some() { TURN } else { RECONNECT };
        let mut changed = false;
        match received.recv_timeout(wait) {
            Ok(next) => {
                // A notice that opens again opens in full.
                if text.is_none() {
                    is_minimized = false;
                }
                text = next;
                changed = true;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // Only the newest word counts.
        while let Ok(next) = received.try_recv() {
            text = next;
            changed = true;
        }
        if text.is_some() && window.is_none() && Instant::now() >= next_connect {
            next_connect = Instant::now() + RECONNECT;
            window = Window::open(display).ok();
            changed = true;
        }
        let Some(open) = window.as_mut() else {
            continue;
        };
        let turned = (|| -> Result<(), ()> {
            let clicked = open.events()?;
            if let (Some((x, y)), Some(shown)) = (clicked, text.as_ref()) {
                let layout = layout(open.metrics, shown, is_minimized);
                if is_minimized {
                    is_minimized = false;
                    changed = true;
                } else if layout.minimize.is_some_and(|area| area.contains(x, y)) {
                    is_minimized = true;
                    changed = true;
                } else if layout.disconnect.is_some_and(|area| area.contains(x, y)) {
                    disconnect.store(true, Ordering::Release);
                }
            }
            match &text {
                Some(shown) => open.show(shown, is_minimized, changed || open.exposed),
                None => open.hide(),
            }
        })();
        if turned.is_err() {
            // The server went away: try again later with a new connection.
            window = None;
        }
    }
}

/// A rectangle in the window's pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

impl Area {
    fn contains(self, x: i16, y: i16) -> bool {
        x >= self.x
            && y >= self.y
            && i32::from(x) < i32::from(self.x) + i32::from(self.width)
            && i32::from(y) < i32::from(self.y) + i32::from(self.height)
    }
}

/// The core font's size, in pixels: every character is as wide as `width`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Metrics {
    width: u16,
    ascent: u16,
    descent: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    width: u16,
    height: u16,
    disconnect: Option<Area>,
    minimize: Option<Area>,
}

fn text_width(metrics: Metrics, text: &str) -> u16 {
    u16::try_from(text.len())
        .unwrap_or(u16::MAX)
        .saturating_mul(metrics.width)
}

/// The mark, the two lines, then Disconnect and Minimize on the right; or the pill alone,
/// which is all one button.
fn layout(metrics: Metrics, text: &NoticeText, is_minimized: bool) -> Layout {
    let line = metrics.ascent + metrics.descent;
    if is_minimized {
        return Layout {
            width: 12 + 8 + 8 + text_width(metrics, &text.pill) + 12,
            height: line + 12,
            disconnect: None,
            minimize: None,
        };
    }
    let height = 12 + line + 4 + line + 12;
    let button_height = line + 8;
    let button = |x: u16, word: &str| Area {
        x: x as i16,
        y: ((height - button_height) / 2) as i16,
        width: text_width(metrics, word) + 16,
        height: button_height,
    };
    let mut x =
        12 + 8 + 8 + text_width(metrics, &text.title).max(text_width(metrics, &text.detail)) + 16;
    let disconnect = text.disconnect.as_deref().map(|word| {
        let area = button(x, word);
        x += area.width + 8;
        area
    });
    let minimize = button(x, &text.minimize);
    Layout {
        width: x + minimize.width + 12,
        height,
        disconnect,
        minimize: Some(minimize),
    }
}

const BACKGROUND: (u8, u8, u8) = (32, 32, 36);
const BUTTON: (u8, u8, u8) = (58, 58, 64);
const TEXT: (u8, u8, u8) = (240, 240, 242);
const SECONDARY: (u8, u8, u8) = (172, 172, 180);
/// RDX orange, the one colour the notice carries: the square mark that says the screen is
/// viewed (the apps' Grid status mark).
const ACCENT: (u8, u8, u8) = (0xC2, 0x41, 0x0C);

struct Pixels {
    background: u32,
    button: u32,
    text: u32,
    secondary: u32,
    accent: u32,
}

struct Window {
    connection: RustConnection,
    window: u32,
    gc: u32,
    metrics: Metrics,
    pixels: Pixels,
    /// The primary monitor's top edge and centre, in the root window's pixels.
    top: i16,
    centre: i16,
    is_mapped: bool,
    exposed: bool,
    last: Option<Layout>,
}

impl Window {
    fn open(display: &str) -> Result<Self, ()> {
        let (connection, screen) = connect_display(display, CONNECT_WITHIN).map_err(|_| ())?;
        let root = connection.setup().roots.get(screen).ok_or(())?.clone();
        let colormap = root.default_colormap;
        let pixel = |(red, green, blue): (u8, u8, u8)| -> Result<u32, ()> {
            let wide = |value: u8| u16::from(value) * 257;
            Ok(connection
                .alloc_color(colormap, wide(red), wide(green), wide(blue))
                .map_err(|_| ())?
                .reply()
                .map_err(|_| ())?
                .pixel)
        };
        let pixels = Pixels {
            background: pixel(BACKGROUND)?,
            button: pixel(BUTTON)?,
            text: pixel(TEXT)?,
            secondary: pixel(SECONDARY)?,
            accent: pixel(ACCENT)?,
        };
        let (mut top, mut centre) = (0, (root.width_in_pixels / 2) as i16);
        if let Ok(monitors) = connection
            .randr_get_monitors(root.root, true)
            .map_err(|_| ())
            .and_then(|cookie| cookie.reply().map_err(|_| ()))
        {
            let primary = monitors
                .monitors
                .iter()
                .find(|monitor| monitor.primary)
                .or(monitors.monitors.first());
            if let Some(monitor) = primary {
                top = monitor.y;
                centre = monitor.x.saturating_add((monitor.width / 2) as i16);
            }
        }
        let font = connection.generate_id().map_err(|_| ())?;
        connection
            .open_font(font, b"fixed")
            .map_err(|_| ())?
            .check()
            .map_err(|_| ())?;
        let bounds = connection
            .query_font(font)
            .map_err(|_| ())?
            .reply()
            .map_err(|_| ())?;
        let metrics = Metrics {
            width: u16::try_from(bounds.max_bounds.character_width)
                .unwrap_or(6)
                .max(1),
            ascent: u16::try_from(bounds.font_ascent).unwrap_or(10),
            descent: u16::try_from(bounds.font_descent).unwrap_or(3),
        };
        let window = connection.generate_id().map_err(|_| ())?;
        connection
            .create_window(
                root.root_depth,
                window,
                root.root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .background_pixel(pixels.background)
                    .override_redirect(1)
                    .event_mask(EventMask::EXPOSURE | EventMask::BUTTON_PRESS),
            )
            .map_err(|_| ())?
            .check()
            .map_err(|_| ())?;
        let _ = connection.change_property8(
            x11rb::protocol::xproto::PropMode::REPLACE,
            window,
            x11rb::protocol::xproto::AtomEnum::WM_NAME,
            x11rb::protocol::xproto::AtomEnum::STRING,
            b"RDX",
        );
        let gc = connection.generate_id().map_err(|_| ())?;
        connection
            .create_gc(
                gc,
                window,
                &CreateGCAux::new()
                    .font(font)
                    .foreground(pixels.text)
                    .background(pixels.background),
            )
            .map_err(|_| ())?;
        connection.close_font(font).map_err(|_| ())?;
        connection.flush().map_err(|_| ())?;
        Ok(Self {
            connection,
            window,
            gc,
            metrics,
            pixels,
            top,
            centre,
            is_mapped: false,
            exposed: false,
            last: None,
        })
    }

    /// Reads the server's events: whether the window must be drawn again, and where a click
    /// landed, if one did.
    fn events(&mut self) -> Result<Option<(i16, i16)>, ()> {
        let mut clicked = None;
        while let Some(event) = self.connection.poll_for_event().map_err(|_| ())? {
            match event {
                Event::Expose(_) => self.exposed = true,
                Event::ButtonPress(press) if press.detail == 1 => {
                    clicked = Some((press.event_x, press.event_y));
                }
                _ => {}
            }
        }
        Ok(clicked)
    }

    fn hide(&mut self) -> Result<(), ()> {
        if self.is_mapped {
            self.connection.unmap_window(self.window).map_err(|_| ())?;
            self.connection.flush().map_err(|_| ())?;
            self.is_mapped = false;
        }
        Ok(())
    }

    fn show(&mut self, text: &NoticeText, is_minimized: bool, redraw: bool) -> Result<(), ()> {
        let layout = layout(self.metrics, text, is_minimized);
        let mut configure = ConfigureWindowAux::new().stack_mode(StackMode::ABOVE);
        if self.last != Some(layout) {
            configure = configure
                .x(i32::from(self.centre) - i32::from(layout.width / 2))
                .y(i32::from(self.top) + 8)
                .width(u32::from(layout.width))
                .height(u32::from(layout.height));
        }
        // Raised on every turn: a window opened since must not cover the notice.
        self.connection
            .configure_window(self.window, &configure)
            .map_err(|_| ())?;
        if !self.is_mapped {
            self.connection.map_window(self.window).map_err(|_| ())?;
            self.is_mapped = true;
        }
        if redraw || self.last != Some(layout) {
            self.draw(text, is_minimized, layout)?;
        }
        self.last = Some(layout);
        self.exposed = false;
        self.connection.flush().map_err(|_| ())
    }

    fn draw(&self, text: &NoticeText, is_minimized: bool, layout: Layout) -> Result<(), ()> {
        let c = &self.connection;
        let fill = |pixel: u32, area: Area| -> Result<(), ()> {
            c.change_gc(
                self.gc,
                &x11rb::protocol::xproto::ChangeGCAux::new().foreground(pixel),
            )
            .map_err(|_| ())?;
            c.poly_fill_rectangle(
                self.window,
                self.gc,
                &[Rectangle {
                    x: area.x,
                    y: area.y,
                    width: area.width,
                    height: area.height,
                }],
            )
            .map_err(|_| ())?;
            Ok(())
        };
        let write = |pixel: u32, behind: u32, x: i16, y: i16, words: &str| -> Result<(), ()> {
            c.change_gc(
                self.gc,
                &x11rb::protocol::xproto::ChangeGCAux::new()
                    .foreground(pixel)
                    .background(behind),
            )
            .map_err(|_| ())?;
            let bytes: Vec<u8> = words.bytes().filter(u8::is_ascii).collect();
            c.image_text8(self.window, self.gc, x, y, &bytes)
                .map_err(|_| ())?;
            Ok(())
        };
        let whole = Area {
            x: 0,
            y: 0,
            width: layout.width,
            height: layout.height,
        };
        fill(self.pixels.background, whole)?;
        let middle = (layout.height / 2) as i16;
        c.change_gc(
            self.gc,
            &x11rb::protocol::xproto::ChangeGCAux::new().foreground(self.pixels.accent),
        )
        .map_err(|_| ())?;
        c.poly_fill_rectangle(
            self.window,
            self.gc,
            &[Rectangle {
                x: 12,
                y: middle - 4,
                width: 8,
                height: 8,
            }],
        )
        .map_err(|_| ())?;
        let m = self.metrics;
        let line = (m.ascent + m.descent) as i16;
        let baseline = |top: i16| top + m.ascent as i16;
        if is_minimized {
            write(
                self.pixels.text,
                self.pixels.background,
                28,
                baseline(middle - line / 2),
                &text.pill,
            )?;
            return Ok(());
        }
        write(
            self.pixels.text,
            self.pixels.background,
            28,
            baseline(12),
            &text.title,
        )?;
        write(
            self.pixels.secondary,
            self.pixels.background,
            28,
            baseline(12 + line + 4),
            &text.detail,
        )?;
        for (area, word) in [
            (layout.disconnect, text.disconnect.as_deref()),
            (layout.minimize, Some(text.minimize.as_str())),
        ] {
            let (Some(area), Some(word)) = (area, word) else {
                continue;
            };
            fill(self.pixels.button, area)?;
            write(
                self.pixels.text,
                self.pixels.button,
                area.x + 8,
                baseline(area.y + 4),
                word,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const METRICS: Metrics = Metrics {
        width: 6,
        ascent: 10,
        descent: 3,
    };

    fn text(disconnect: bool) -> NoticeText {
        NoticeText {
            title: "Your screen is being viewed through RDX".into(),
            detail: "One of your devices on your tailnet is connected".into(),
            pill: "Viewed through RDX".into(),
            minimize: "Minimize".into(),
            disconnect: disconnect.then(|| "Disconnect".into()),
        }
    }

    /// The two lines come first, then Disconnect, then Minimize, none over another and all
    /// inside the window.
    #[test]
    fn the_buttons_follow_the_lines_inside_the_notice() {
        let layout = layout(METRICS, &text(true), false);
        let disconnect = layout.disconnect.expect("Disconnect is offered");
        let minimize = layout.minimize.expect("the notice can be minimized");
        let lines = 28 + 48 * 6;
        assert!(i32::from(disconnect.x) >= lines);
        assert!(minimize.x > disconnect.x + disconnect.width as i16);
        assert!(minimize.x as u16 + minimize.width < layout.width);
        assert!(minimize.y >= 0 && minimize.y as u16 + minimize.height <= layout.height);
        assert!(minimize.contains(minimize.x, minimize.y));
        assert!(!disconnect.contains(minimize.x, minimize.y));
    }

    /// Without Disconnect, Minimize takes its place and nothing answers a click there.
    #[test]
    fn a_viewer_that_cannot_be_disconnected_gets_no_disconnect_button() {
        let with = layout(METRICS, &text(true), false);
        let without = layout(METRICS, &text(false), false);
        assert_eq!(without.disconnect, None);
        assert_eq!(
            without.minimize.map(|area| area.x),
            with.disconnect.map(|area| area.x)
        );
    }

    /// The pill is smaller than the notice and is all one button.
    #[test]
    fn the_pill_is_smaller_than_the_notice_and_has_no_buttons() {
        let full = layout(METRICS, &text(true), false);
        let pill = layout(METRICS, &text(true), true);
        assert!(pill.width < full.width && pill.height < full.height);
        assert_eq!((pill.disconnect, pill.minimize), (None, None));
    }

    /// Only a change reaches the thread, and closing the notice drops a Disconnect that was
    /// chosen as the session ended.
    #[test]
    fn closing_the_notice_drops_a_disconnect_left_over() {
        let mut notice = ViewingNotice {
            updates: None,
            said: None,
            disconnect: Arc::new(AtomicBool::new(false)),
        };
        notice.show(Some(text(true)));
        notice.disconnect.store(true, Ordering::Release);
        notice.show(Some(text(true)));
        assert!(notice.take_disconnect());
        notice.disconnect.store(true, Ordering::Release);
        notice.show(None);
        assert!(!notice.take_disconnect());
    }
}
