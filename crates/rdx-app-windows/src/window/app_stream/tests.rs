//! One application's window (app-stream design) by its rules, without a window: the window
//! takes the host window's points at this display's scale, the person's resize goes to the
//! host and the host's size is never asked back, a press in the remote title bar moves the
//! window once it travels more than 3 points, and its top edge resizes it. What the host says and
//! what the window does are given as values.

use super::*;

/// What a display of 1440 by 870 points holds, the size the macOS app's rules are tried at.
const SCREEN: Points = Points {
    width: 1440.0,
    height: 870.0,
};

fn points(width: f64, height: f64) -> Points {
    Points { width, height }
}

fn host(width: u16, height: u16) -> HostPoints {
    HostPoints { width, height }
}

fn pixels(width: u32, height: u32) -> Size {
    Size { width, height }
}

#[test]
fn the_window_takes_the_host_windows_points_shrunk_with_their_shape_to_the_screen() {
    let fit = |host: HostPoints| content_size(host, SCREEN);
    assert_eq!(fit(host(800, 600)), Some(points(800.0, 600.0)));
    assert_eq!(
        fit(host(2880, 1000)),
        Some(points(1440.0, 500.0)),
        "limited by the width, its shape kept"
    );
    assert_eq!(
        fit(host(3000, 2001)),
        Some(points(1304.0, 870.0)),
        "whole points, never past the screen"
    );
    assert_eq!(fit(host(0, 600)), None, "an opening window has no size yet");
}

/// A host point is a point here, a DIP: at 150 % the window has half as many pixels again,
/// and the pixels it has read back as the points they came from.
#[test]
fn points_are_pixels_at_this_displays_scale() {
    assert_eq!(pixels_of(points(800.0, 600.0), 96), pixels(800, 600));
    assert_eq!(pixels_of(points(800.0, 600.0), 144), pixels(1200, 900));
    assert_eq!(pixels_of(points(801.0, 601.0), 120), pixels(1001, 751));
    assert_eq!(points_of(pixels(1200, 900), 144), points(800.0, 600.0));
    assert_eq!(points_of(pixels(1001, 751), 120), points(800.8, 600.8));
}

#[test]
fn the_title_bar_strip_is_the_hosts_height_or_a_standard_one_scaled_like_the_picture() {
    let window = host(1000, 800);
    let contains = |y: f64, reported: u16, client_height: f64| {
        title_bar_contains(y, reported, window, client_height)
    };
    assert!(contains(27.5, 0, 800.0), "a host that does not say: 28 pt");
    assert!(!contains(28.0, 0, 800.0));
    assert!(
        contains(25.5, 52, 400.0),
        "the host's 52 pt shown at half size"
    );
    assert!(!contains(26.0, 52, 400.0));
    assert!(
        contains(77.5, 52, 1200.0),
        "and at 150 %, in this display's pixels"
    );
    assert!(!contains(-1.0, 52, 400.0), "above the picture");
}

#[test]
fn the_hosts_size_becomes_the_windows_and_is_never_asked_back() {
    let mut sizing = AppWindowSizing::default();
    let window = host(900, 600);
    assert_eq!(
        sizing.target(window, points(1280.0, 800.0), SCREEN, false, 0),
        Some(points(900.0, 600.0))
    );
    assert_eq!(
        sizing.resized(points(900.0, 600.0), 10),
        None,
        "the window's own resize to the host's size"
    );
    assert_eq!(
        sizing.target(window, points(900.0, 600.0), SCREEN, false, 20),
        None,
        "nothing to change"
    );
    // A host window larger than the screen is shown smaller, and the host is not asked to
    // shrink.
    assert_eq!(
        sizing.target(host(2880, 1000), points(900.0, 600.0), SCREEN, false, 30),
        Some(points(1440.0, 500.0))
    );
    assert_eq!(sizing.resized(points(1440.0, 500.0), 40), None);
    // The window moved to a display of another scale keeps its points: nothing is asked.
    assert_eq!(
        sizing.resized(points_of(pixels_of(points(1440.0, 500.0), 144), 144), 50),
        None
    );
}

#[test]
fn the_persons_resize_is_asked_for_and_held_against_older_states_until_the_host_answers() {
    fn target(
        sizing: &mut AppWindowSizing,
        window: HostPoints,
        current: Points,
        is_live_resizing: bool,
        now: u64,
    ) -> Option<Points> {
        sizing.target(window, current, SCREEN, is_live_resizing, now)
    }
    let mut sizing = AppWindowSizing::default();
    let _ = target(&mut sizing, host(900, 600), points(1280.0, 800.0), false, 0);
    assert_eq!(
        sizing.resized(points(1000.4, 700.6), 100),
        Some(host(1000, 701))
    );
    assert_eq!(
        target(
            &mut sizing,
            host(900, 600),
            points(1000.0, 701.0),
            true,
            200
        ),
        None,
        "never during the drag"
    );
    assert_eq!(
        target(
            &mut sizing,
            host(900, 600),
            points(1000.0, 701.0),
            false,
            300
        ),
        None,
        "an older state does not undo it"
    );
    assert_eq!(
        target(
            &mut sizing,
            host(1000, 701),
            points(1000.0, 701.0),
            false,
            900
        ),
        None,
        "the host took it"
    );

    // The application keeps a minimum of its own: once the hold is over, the host's size
    // wins.
    assert_eq!(
        sizing.resized(points(200.0, 100.0), 1000),
        Some(host(200, 100))
    );
    let held = 1000 + HOLD_MS;
    assert_eq!(
        target(
            &mut sizing,
            host(400, 300),
            points(200.0, 100.0),
            false,
            held - 1
        ),
        None
    );
    assert_eq!(
        target(
            &mut sizing,
            host(400, 300),
            points(200.0, 100.0),
            false,
            held
        ),
        Some(points(400.0, 300.0))
    );
    assert_eq!(
        sizing.resized(points(400.0, 300.0), held + 1),
        None,
        "the size taken from the host"
    );

    assert_eq!(
        sizing.resized(points(500.0, 400.0), held + 100),
        Some(host(500, 400))
    );
    assert_eq!(
        sizing.resized(points(400.0, 300.0), held + 110),
        Some(host(400, 300)),
        "back to the host's size while another is asked for: asked again, or the other would win"
    );
}

#[test]
fn a_press_in_the_title_bar_is_a_click_until_it_moves_more_than_three_points_then_it_drags() {
    let mut press = TitleBarPress::new((100, 500));
    assert!(!press.moved((103, 500), 96), "3 pt is still a click");
    assert!(press.moved((102, 503), 96));
    assert!(
        press.moved((100, 501), 96),
        "a drag stays one when it comes back near its start"
    );

    // At 150 % three points are four and a half pixels.
    let mut scaled = TitleBarPress::new((100, 500));
    assert!(!scaled.moved((104, 500), 144));
    assert!(scaled.moved((105, 500), 144));
}

/// The window keeps the system's resize borders at its sides and bottom, outside the picture,
/// and has none at its top: a band of the picture's top edge resizes it there, its ends both
/// ways, and the rest of the picture is the picture's.
#[test]
fn the_top_band_of_the_window_resizes_it_and_the_rest_is_the_picture() {
    let at = |x, y| top_edge_at((x, y), 800, 6, 16);
    assert_eq!(at(400, 0), Edge::Top);
    assert_eq!(at(400, 5), Edge::Top);
    assert_eq!(at(400, 6), Edge::None);
    assert_eq!(at(400, 300), Edge::None);
    assert_eq!(at(15, 2), Edge::TopLeft);
    assert_eq!(at(16, 2), Edge::Top);
    assert_eq!(at(784, 1), Edge::TopRight);
    assert_eq!(at(783, 1), Edge::Top);
    assert_eq!(at(400, -1), Edge::None, "above the client area");
    assert_eq!(at(-1, 2), Edge::None);
    assert_eq!(at(800, 2), Edge::None);
}

/// A window that takes another size keeps its top left, and is moved only as far as it takes
/// to stand inside the screen's work area; the first showing is centred in it.
#[test]
fn a_resized_window_keeps_its_top_left_inside_the_work_area() {
    let work = Area {
        left: 0,
        top: 40,
        right: 1920,
        bottom: 1080,
    };
    assert_eq!(kept_inside((100, 200), pixels(800, 600), work), (100, 200));
    assert_eq!(
        kept_inside((1500, 700), pixels(800, 600), work),
        (1120, 480)
    );
    assert_eq!(kept_inside((-50, 0), pixels(800, 600), work), (0, 40));
    assert_eq!(
        kept_inside((300, 300), pixels(2400, 1200), work),
        (0, 40),
        "larger than the area: its top left at the area's"
    );
    assert_eq!(centred(pixels(800, 600), work), (560, 260));
}

/// The tab that shows and hides the pill stands centred on the top edge of the picture, just
/// outside it, so that it covers none of the application's window; at 150 % it is half as
/// large again. Where the work area leaves it no room above, and on a maximised window, it
/// stands just inside the top edge instead.
#[test]
fn the_tab_stands_centred_above_the_picture_or_just_inside_where_there_is_no_room() {
    let work = Area {
        left: 0,
        top: 40,
        right: 1920,
        bottom: 1080,
    };
    let client = |top: i32| Area {
        left: 100,
        top,
        right: 900,
        bottom: top + 600,
    };
    let outside = |left, top, right, bottom| TabPlace {
        rect: Area {
            left,
            top,
            right,
            bottom,
        },
        is_inside: false,
    };
    let inside = |left, top, right, bottom| TabPlace {
        rect: Area {
            left,
            top,
            right,
            bottom,
        },
        is_inside: true,
    };
    assert_eq!(
        tab_place(client(200), work, false, 96),
        outside(482, 190, 518, 200)
    );
    assert_eq!(
        tab_place(client(200), work, false, 144),
        outside(473, 185, 527, 200)
    );
    assert_eq!(
        tab_place(client(50), work, false, 96),
        outside(482, 40, 518, 50),
        "exactly room enough above"
    );
    assert_eq!(
        tab_place(client(45), work, false, 96),
        inside(482, 45, 518, 55),
        "no room above in the work area"
    );
    assert_eq!(
        tab_place(client(200), work, true, 96),
        inside(482, 200, 518, 210),
        "a maximised window has the screen's edge above it"
    );
}

fn client_at(left: i32, top: i32, width: i32) -> Area {
    Area {
        left,
        top,
        right: left + width,
        bottom: top + 600,
    }
}

/// The caption bar covers the top 32 points of the picture across its width. Only the top
/// 4 points of the edge bring it up while it is hidden, only within the picture's width, and
/// once up the whole bar counts as the pointer being on it. Both scale with the display.
#[test]
fn the_caption_bar_is_brought_up_by_the_top_edge_and_kept_by_the_bar() {
    let client = client_at(100, 200, 800);
    assert_eq!(
        caption_place(client, 96),
        Area {
            left: 100,
            top: 200,
            right: 900,
            bottom: 232
        }
    );
    assert_eq!(caption_place(client, 144).bottom, 248);
    let at = |x, y, dpi| caption_pointer((x, y), client, dpi);
    assert_eq!(at(500, 200, 96), CaptionPointer::Edge);
    assert_eq!(at(500, 203, 96), CaptionPointer::Edge);
    assert_eq!(at(500, 204, 96), CaptionPointer::Bar);
    assert_eq!(at(500, 231, 96), CaptionPointer::Bar);
    assert_eq!(at(500, 232, 96), CaptionPointer::Away);
    assert_eq!(at(500, 199, 96), CaptionPointer::Away, "above the picture");
    assert_eq!(at(99, 200, 96), CaptionPointer::Away, "left of the picture");
    assert_eq!(
        at(900, 200, 96),
        CaptionPointer::Away,
        "right of the picture"
    );
    assert_eq!(at(500, 205, 144), CaptionPointer::Edge, "6 pixels at 150 %");
    assert_eq!(at(500, 206, 144), CaptionPointer::Bar);
}

/// A pointer that brushes the edge brings the bar up at once, and it stays up for at least
/// [`CAPTION_HOLD_MS`] wherever the pointer goes. After that a pointer that leaves takes the bar
/// down only after a short delay that coming back cancels. A window that stops being fit for
/// the bar (not the foreground, in a drag, minimised) takes it down at once, even in the hold,
/// and the bar then needs the edge again.
#[test]
fn the_caption_bar_holds_after_the_reveal_then_waits_a_moment_before_it_hides() {
    let mut reveal = CaptionReveal::default();
    assert!(
        !reveal.update(true, CaptionPointer::Bar, 0),
        "the bar alone does not bring it up"
    );
    assert!(reveal.update(true, CaptionPointer::Edge, 10));
    let held_until = 10 + CAPTION_HOLD_MS;
    assert!(reveal.update(true, CaptionPointer::Away, 30));
    assert!(
        reveal.update(true, CaptionPointer::Away, 30 + CAPTION_HIDE_MS + 100),
        "away longer than the delay, but inside the hold"
    );
    assert!(reveal.update(true, CaptionPointer::Away, held_until - 1));
    assert!(
        !reveal.update(true, CaptionPointer::Away, held_until),
        "the hold is over and the pointer has been away"
    );
    assert!(
        !reveal.update(true, CaptionPointer::Bar, held_until + 10),
        "hidden: the bar does not bring itself up"
    );

    assert!(reveal.update(true, CaptionPointer::Edge, 10_000));
    let held_until = 10_000 + CAPTION_HOLD_MS;
    assert!(reveal.update(true, CaptionPointer::Bar, held_until + 10));
    assert!(reveal.update(true, CaptionPointer::Away, held_until + 20));
    assert!(reveal.update(
        true,
        CaptionPointer::Away,
        held_until + 20 + CAPTION_HIDE_MS - 1
    ));
    assert!(
        reveal.update(true, CaptionPointer::Bar, held_until + 20 + CAPTION_HIDE_MS),
        "back in time"
    );
    assert!(reveal.update(true, CaptionPointer::Away, held_until + 1000));
    assert!(!reveal.update(
        true,
        CaptionPointer::Away,
        held_until + 1000 + CAPTION_HIDE_MS
    ));

    assert!(reveal.update(true, CaptionPointer::Edge, 20_000));
    assert!(
        !reveal.update(false, CaptionPointer::Bar, 20_010),
        "not allowed: gone at once, hold or not"
    );
    assert!(!reveal.update(true, CaptionPointer::Bar, 20_020));
    assert!(reveal.update(true, CaptionPointer::Edge, 20_030));
    assert!(
        reveal.update(true, CaptionPointer::Away, 20_030 + CAPTION_HOLD_MS - 1),
        "the hold runs again from the new reveal"
    );
    assert!(!reveal.update(
        true,
        CaptionPointer::Away,
        20_030 + CAPTION_HOLD_MS - 1 + CAPTION_HIDE_MS
    ));
}

/// The buttons stand at the bar's right edge, 46 points wide each, Close last; a window too
/// narrow for them shares its width between them. The resize band above the bar's face goes
/// to the window, and anything else on the bar moves it.
#[test]
fn the_caption_bar_has_its_buttons_at_the_right_and_leaves_the_resize_band_to_the_window() {
    let hit = |x, y, width, dpi, through| caption_hit((x, y), width, dpi, through);
    let button = CaptionHit::Button;
    assert_eq!(hit(861, 10, 1000, 96, 0), CaptionHit::Title);
    assert_eq!(hit(862, 10, 1000, 96, 0), button(CaptionButton::Minimize));
    assert_eq!(hit(907, 10, 1000, 96, 0), button(CaptionButton::Minimize));
    assert_eq!(hit(908, 10, 1000, 96, 0), button(CaptionButton::Maximize));
    assert_eq!(hit(954, 10, 1000, 96, 0), button(CaptionButton::Close));
    assert_eq!(hit(999, 10, 1000, 96, 0), button(CaptionButton::Close));
    assert_eq!(
        hit(1000, 10, 1000, 96, 0),
        CaptionHit::Title,
        "past the bar"
    );
    assert_eq!(hit(792, 10, 1000, 144, 0), CaptionHit::Title);
    assert_eq!(hit(793, 10, 1000, 144, 0), button(CaptionButton::Minimize));
    assert_eq!(
        hit(5, 10, 90, 96, 0),
        button(CaptionButton::Minimize),
        "three shares of 90"
    );
    assert_eq!(hit(89, 10, 90, 96, 0), button(CaptionButton::Close));
    assert_eq!(
        hit(999, 7, 1000, 96, 8),
        CaptionHit::Through,
        "above the face"
    );
    assert_eq!(hit(500, 7, 1000, 96, 8), CaptionHit::Through);
    assert_eq!(hit(999, 8, 1000, 96, 8), button(CaptionButton::Close));
    assert_eq!(
        caption_button_span(CaptionButton::Close, 1000, 96),
        (954, 1000)
    );
}

/// The caption buttons are drawn from the Segoe icon fonts' code points, and the middle one is
/// the maximise glyph until the window is maximised, then the restore glyph.
#[test]
fn the_maximise_button_shows_restore_once_the_window_is_maximised() {
    assert_eq!(caption_glyph(CaptionButton::Minimize, false), '\u{E921}');
    assert_eq!(caption_glyph(CaptionButton::Maximize, false), '\u{E922}');
    assert_eq!(caption_glyph(CaptionButton::Maximize, true), '\u{E923}');
    assert_eq!(caption_glyph(CaptionButton::Close, true), '\u{E8BB}');
}

/// A stream window's taskbar id names its application, so its windows share one button apart
/// from RDX's, and stays within what Windows takes: 128 characters, no spaces.
#[test]
fn a_stream_window_has_a_taskbar_id_of_its_application() {
    assert_eq!(
        stream_model_id("com.apple.MobileSMS"),
        "RDX.Stream.com.apple.MobileSMS"
    );
    assert_eq!(
        stream_model_id("com.ex_ample app"),
        "RDX.Stream.com.ex-ample-app"
    );
    let long = stream_model_id(&format!("com.example.{}", "a".repeat(243)));
    assert_eq!(long.len(), 128);
    assert!(long.starts_with("RDX.Stream.com.example.aaa"));
}
