use super::*;
use rdx_input::app_window::{
    decode_icon, decode_state, encode_open, encode_size, EndReason, IconAssembly, Phase,
    APP_WINDOW_VERSION, ICON_CHUNK_BYTES, SIZE_INTERVAL, SIZE_SETTLE, STATE_INTERVAL,
};
use std::cell::{Cell, RefCell};

/// The host as the machine sees it: what it was asked, the states it has read and the icon it
/// made.
#[derive(Default)]
struct Host {
    opened: RefCell<Vec<String>>,
    reads_icon: Cell<Option<bool>>,
    sizes: RefCell<Vec<Size>>,
    states: RefCell<Vec<State>>,
    icon: RefCell<Option<Icon>>,
    icon_asks: Cell<usize>,
}

impl AppWindowPlatform for Host {
    fn open(&self, app: &str, reads_icon: bool) {
        self.opened.borrow_mut().push(app.to_owned());
        self.reads_icon.set(Some(reads_icon));
    }
    fn resize(&self, size: Size) {
        self.sizes.borrow_mut().push(size);
    }
    fn take_state(&self) -> Option<State> {
        let mut states = self.states.borrow_mut();
        (!states.is_empty()).then(|| states.remove(0))
    }
    fn take_icon(&self) -> Option<Icon> {
        self.icon_asks.set(self.icon_asks.get() + 1);
        self.icon.borrow_mut().take()
    }
}

fn ms(milliseconds: u64) -> Duration {
    Duration::from_millis(milliseconds)
}

fn shown(width_pt: u16) -> State {
    State {
        phase: Phase::Shown,
        width_pt,
        height_pt: 600,
        scale_percent: 200,
        title_bar_pt: 0,
        title: "Notes".into(),
    }
}

fn size(width_pt: u16) -> Size {
    Size {
        width_pt,
        height_pt: 600,
    }
}

/// The viewer names its application once, and the window takes the size it asked for last
/// once that held still; a second APP_OPEN, or a malformed message, ends the session.
#[test]
fn the_viewer_opens_one_application_and_sizes_its_window_in_points() {
    let host = Host::default();
    let mut window = AppWindow::new();
    // A size asked for before the application opened is kept for it.
    window
        .size(&encode_size(size(800)).unwrap(), ms(0))
        .unwrap();
    window
        .open(&encode_open("com.apple.Notes").unwrap(), &host)
        .unwrap();
    assert_eq!(*host.opened.borrow(), ["com.apple.Notes"]);
    window
        .size(&encode_size(size(900)).unwrap(), ms(100))
        .unwrap();
    window.turn(ms(100) + SIZE_SETTLE - ms(1), &host).unwrap();
    assert!(host.sizes.borrow().is_empty());
    window.turn(ms(100) + SIZE_SETTLE, &host).unwrap();
    assert_eq!(*host.sizes.borrow(), [size(900)]);
    window
        .size(&encode_size(size(1000)).unwrap(), ms(450))
        .unwrap();
    window.turn(ms(450) + SIZE_SETTLE, &host).unwrap();
    assert_eq!(host.sizes.borrow().len(), 1, "spaced by SIZE_INTERVAL");
    window
        .turn(ms(100) + SIZE_SETTLE + SIZE_INTERVAL, &host)
        .unwrap();
    assert_eq!(*host.sizes.borrow(), [size(900), size(1000)]);

    let again = window.open(&encode_open("com.apple.TextEdit").unwrap(), &host);
    assert_eq!(again, Err("app_window_invalid"));
    assert_eq!(host.opened.borrow().len(), 1);
    let mut fresh = AppWindow::new();
    assert_eq!(
        fresh.open(b"RDXI\x01\x47\x01\x00", &host),
        Err("app_window_invalid")
    );
    assert_eq!(
        fresh.size(b"RDXI\x01\x48\x01\x00\x00\x00\x02\x58", ms(0)),
        Err("app_window_invalid")
    );
}

/// A viewer that names no application ends its session once [`OPEN_WAIT`] has passed.
#[test]
fn a_session_whose_viewer_names_no_application_ends() {
    let host = Host::default();
    let mut window = AppWindow::new();
    window.turn(OPEN_WAIT - ms(1), &host).unwrap();
    assert_eq!(window.due_at(), Some(OPEN_WAIT));
    assert_eq!(window.turn(OPEN_WAIT, &host), Err("app_open_timeout"));
}

/// The viewer is told the newest state, at most once each [`STATE_INTERVAL`]; the window's end
/// goes at once, and the session ends once that state is written, or [`END_WAIT`] after the
/// end when it never is.
#[test]
fn states_are_spaced_and_an_end_goes_at_once_then_ends_the_session() {
    let host = Host::default();
    let mut window = AppWindow::new();
    window
        .open(&encode_open("com.apple.Notes").unwrap(), &host)
        .unwrap();
    host.states.borrow_mut().push(shown(800));
    window.turn(ms(0), &host).unwrap();
    let first = window.state_due(ms(0)).expect("the first state at once");
    assert_eq!(decode_state(&first), Ok(shown(800)));
    window.state_sent(ms(0));
    assert_eq!(window.state_due(ms(1)), None);

    host.states.borrow_mut().extend([shown(900), shown(1000)]);
    window.turn(ms(50), &host).unwrap();
    window.turn(ms(100), &host).unwrap();
    assert_eq!(window.state_due(STATE_INTERVAL - ms(1)), None);
    assert_eq!(window.due_at(), Some(STATE_INTERVAL));
    let newest = window
        .state_due(STATE_INTERVAL)
        .expect("the newest once spaced");
    assert_eq!(decode_state(&newest), Ok(shown(1000)));
    window.state_sent(STATE_INTERVAL);

    let ended = State {
        phase: Phase::Ended(EndReason::WindowClosed),
        ..shown(1000)
    };
    host.states.borrow_mut().push(ended.clone());
    let at = STATE_INTERVAL + ms(10);
    window.turn(at, &host).unwrap();
    let end = window
        .state_due(at)
        .expect("an end goes within the interval");
    assert_eq!(decode_state(&end), Ok(ended));
    assert!(
        !window.is_ended(at, true),
        "not before it went into the lane"
    );
    window.state_sent(at);
    assert!(!window.is_ended(at, false), "not while it is written");
    assert!(window.is_ended(at, true));

    // Nothing the host reads after the end is told, and the window is not sized again.
    host.states.borrow_mut().push(shown(700));
    window.size(&encode_size(size(640)).unwrap(), at).unwrap();
    window
        .turn(at + SIZE_INTERVAL + SIZE_SETTLE, &host)
        .unwrap();
    assert_eq!(window.state_due(at + STATE_INTERVAL), None);
    assert_eq!(host.sizes.borrow().len(), 0);

    let mut unsent = AppWindow::new();
    unsent
        .open(&encode_open("com.apple.Notes").unwrap(), &host)
        .unwrap();
    host.states.borrow_mut().clear();
    host.states.borrow_mut().push(State {
        phase: Phase::Ended(EndReason::AppQuit),
        ..shown(0)
    });
    unsent.turn(ms(0), &host).unwrap();
    assert!(!unsent.is_ended(END_WAIT - ms(1), true));
    assert_eq!(unsent.due_at(), Some(Duration::ZERO));
    assert!(unsent.is_ended(END_WAIT, true));
}

/// A PNG-shaped picture of `length` bytes.
fn icon(length: usize) -> Icon {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.resize(length, 7);
    Icon { png, edge_px: 64 }
}

/// Every APP_ICON due from `window`, each taken as written.
fn drain_icon(window: &mut AppWindow) -> Vec<Vec<u8>> {
    let mut sent = Vec::new();
    while let Some(chunk) = window.icon_due() {
        assert_eq!(window.icon_due().as_ref(), Some(&chunk), "owed until sent");
        sent.push(chunk);
        window.icon_sent();
    }
    sent
}

/// A viewer whose APP_OPEN says it reads icons is sent the icon the host made, once, chunk
/// by chunk in order; what is left of it when the window ends is not sent.
#[test]
fn the_icon_goes_once_in_order_to_a_viewer_that_reads_it() {
    let host = Host::default();
    let mut window = AppWindow::new();
    window
        .open(&encode_open("com.apple.Notes").unwrap(), &host)
        .unwrap();
    assert_eq!(host.reads_icon.get(), Some(true));
    window.turn(ms(0), &host).unwrap();
    assert_eq!(window.icon_due(), None, "none before the host made it");

    let made = icon(2 * ICON_CHUNK_BYTES + 5);
    host.icon.replace(Some(made.clone()));
    host.states.borrow_mut().push(shown(800));
    window.turn(ms(10), &host).unwrap();
    let sent = drain_icon(&mut window);
    assert_eq!(sent.len(), 3);
    let mut assembly = IconAssembly::default();
    let mut whole = None;
    for chunk in &sent {
        whole = assembly.take(decode_icon(chunk).unwrap()).unwrap();
    }
    assert_eq!(whole, Some(made));
    // Taken once: the host is not asked again.
    let asks = host.icon_asks.get();
    window.turn(ms(20), &host).unwrap();
    window.turn(ms(30), &host).unwrap();
    assert_eq!(host.icon_asks.get(), asks);

    let mut ending = AppWindow::new();
    ending
        .open(&encode_open("com.apple.Notes").unwrap(), &host)
        .unwrap();
    host.icon.replace(Some(icon(ICON_CHUNK_BYTES + 5)));
    ending.turn(ms(0), &host).unwrap();
    assert!(ending.icon_due().is_some());
    ending.icon_sent();
    host.states.borrow_mut().push(State {
        phase: Phase::Ended(EndReason::AppQuit),
        ..shown(0)
    });
    ending.turn(ms(10), &host).unwrap();
    assert_eq!(
        ending.icon_due(),
        None,
        "nothing more once the window ended"
    );
}

/// A viewer whose APP_OPEN is of version 1 does not read APP_ICON, which would end its
/// session: the host makes it none and sends it none. An icon the layout cannot carry goes to
/// no viewer, and the host is not asked for another.
#[test]
fn no_icon_goes_to_a_viewer_that_does_not_read_it_or_when_it_cannot_be_carried() {
    let host = Host::default();
    host.icon.replace(Some(icon(900)));
    let mut older = encode_open("com.apple.Notes").unwrap();
    older[6] = APP_WINDOW_VERSION;
    let mut window = AppWindow::new();
    window.open(&older, &host).unwrap();
    assert_eq!(host.reads_icon.get(), Some(false));
    host.states.borrow_mut().push(shown(800));
    window.turn(ms(0), &host).unwrap();
    assert_eq!(window.icon_due(), None);
    assert_eq!(host.icon_asks.get(), 0, "the host is not asked for one");

    let host = Host::default();
    host.icon.replace(Some(Icon {
        edge_px: 0,
        ..icon(900)
    }));
    let mut window = AppWindow::new();
    window
        .open(&encode_open("com.apple.Notes").unwrap(), &host)
        .unwrap();
    window.turn(ms(0), &host).unwrap();
    window.turn(ms(10), &host).unwrap();
    assert_eq!(window.icon_due(), None);
    assert_eq!(host.icon_asks.get(), 1);
}

/// A still of the window is taken only while the window shows (the native-screenshot design,
/// "The host"): not before the host read it shown, not while it opens again, and never once it
/// ended.
#[test]
fn the_window_shows_for_a_still_only_between_a_shown_state_and_the_next_that_is_not() {
    let host = Host::default();
    let mut window = AppWindow::new();
    window
        .open(&encode_open("com.apple.Notes").unwrap(), &host)
        .unwrap();
    window.turn(ms(0), &host).unwrap();
    assert!(!window.is_shown(), "before the host read the window");
    host.states.borrow_mut().push(shown(800));
    window.turn(ms(10), &host).unwrap();
    assert!(window.is_shown());
    host.states.borrow_mut().push(State {
        phase: Phase::Opening,
        width_pt: 0,
        height_pt: 0,
        scale_percent: 0,
        ..shown(0)
    });
    window.turn(ms(20), &host).unwrap();
    assert!(!window.is_shown(), "while it opens again");
    host.states.borrow_mut().push(shown(800));
    window.turn(ms(30), &host).unwrap();
    assert!(window.is_shown());
    host.states.borrow_mut().push(State {
        phase: Phase::Ended(EndReason::WindowClosed),
        width_pt: 0,
        height_pt: 0,
        scale_percent: 0,
        ..shown(0)
    });
    window.turn(ms(40), &host).unwrap();
    assert!(!window.is_shown(), "once it ended");
}
