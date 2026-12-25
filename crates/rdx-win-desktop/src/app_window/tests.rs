use super::*;
use std::io::Read;

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
    Rect {
        left,
        top,
        right,
        bottom,
    }
}

fn window(handle: u64, file_name: &str, description: &str) -> TopWindow {
    TopWindow {
        handle,
        process: 100 + handle as u32,
        thread: 200 + handle as u32,
        file_name: file_name.to_owned(),
        description: description.to_owned(),
        frame: rect(100, 100, 900, 700),
        dpi: 96,
        is_minimized: false,
    }
}

fn ids(apps: &[ListedApp]) -> Vec<(&str, &str)> {
    apps.iter()
        .map(|app| (app.id.as_str(), app.name.as_str()))
        .collect()
}

/// The list holds each running application that has a window the taskbar would show once, by
/// name: the program's description, else its file name without `.exe`. A program whose file
/// name APP_OPEN cannot carry is left out rather than offered under a name the host could not
/// open.
#[test]
fn the_list_holds_each_app_with_a_window_once_by_name() {
    let windows = [
        window(1, "Notepad.exe", "Notepad"),
        window(2, "notepad.exe", "Notepad"),
        window(4, "my_tool.exe", "Tool"),
        window(5, "Zed.EXE", ""),
        window(6, "", "Unreadable"),
        window(7, "calc-x.exe", "  Calculator  "),
    ];
    assert_eq!(
        ids(&listed_apps(&windows)),
        [
            ("calc-x.exe", "Calculator"),
            ("notepad.exe", "Notepad"),
            ("zed.exe", "Zed"),
        ]
    );
}

/// A session shows the front-most window of the application it named, matched without
/// regard to case, once it is at least 64 points each way at its own DPI; only when it has
/// none on screen does a minimised one do. A window of another application never does.
#[test]
fn a_session_shows_the_front_most_large_window_of_its_app_else_a_minimised_one() {
    let mut tiny = window(1, "Notepad.exe", "");
    tiny.frame = rect(0, 0, 120, 120);
    tiny.dpi = 192;
    let mut minimized = window(2, "Notepad.exe", "");
    minimized.is_minimized = true;
    let other = window(3, "calc.exe", "");
    let large = window(4, "Notepad.exe", "");
    let handle = |windows: &[TopWindow]| pick(windows, "NOTEPAD.EXE").map(|w| w.handle);
    assert_eq!(
        handle(&[tiny.clone(), minimized.clone(), other.clone(), large]),
        Some(4)
    );
    assert_eq!(handle(&[tiny.clone(), minimized, other.clone()]), Some(2));
    assert_eq!(handle(&[tiny, other]), None);
}

/// The window is looked for until it comes, for 10 s from the APP_OPEN, and a session whose
/// application shows none by then ends.
#[test]
fn the_window_is_waited_for_up_to_10_s() {
    let windows = [window(9, "notepad.exe", "")];
    let just_short = WINDOW_WAIT - Duration::from_millis(1);
    assert_eq!(
        find(&windows, "notepad.exe", WINDOW_WAIT),
        Finding::Found(9)
    );
    assert_eq!(find(&windows, "calc.exe", just_short), Finding::Waiting);
    assert_eq!(find(&windows, "calc.exe", WINDOW_WAIT), Finding::TimedOut);
}

/// A point of the picture lands on the window, its first pixel at 0 and its last at 65535,
/// never outside it.
#[test]
fn a_viewer_point_lands_on_the_window_and_never_outside_it() {
    let frame = rect(-1000, 50, -200, 650);
    let at = |x, y| pixel_of(frame, Point { x, y });
    assert_eq!(at(0, 0), Some((-1000, 50)));
    assert_eq!(at(u16::MAX, u16::MAX), Some((-201, 649)));
    assert_eq!(at(32768, 32768), Some((-601, 349)));
    assert_eq!(pixel_of(rect(5, 5, 5, 9), Point { x: 0, y: 0 }), None);
}

/// A pointer event goes only where the window takes it and only on the output input is bound
/// to: another window there, a system that cannot say, a point on another output, or no window
/// shown drops it, and nothing is asked of the system for a point it could not go to anyway. A
/// window of the target's own that is a window by itself (a menu, a popup, a dialog) takes it
/// only while capture shows such windows; otherwise the viewer cannot see it, and it takes
/// nothing.
#[test]
fn a_pointer_event_lands_only_where_the_window_takes_it() {
    let aim = |shows_owned| Aim {
        handle: 7,
        frame: rect(100, 100, 300, 200),
        shows_owned,
    };
    let bound = rect(0, 0, 1920, 1080);
    let point = Point { x: 0, y: u16::MAX };
    for (shows_owned, hit, expected) in [
        (false, Hit::Window, Some((100, 199))),
        (true, Hit::Window, Some((100, 199))),
        (true, Hit::Owned, Some((100, 199))),
        (false, Hit::Owned, None),
        (true, Hit::Other, None),
        (true, Hit::Unknown, None),
    ] {
        let mut asked = None;
        let landed = pointer_target(Some(&aim(shows_owned)), bound, point, |x, y| {
            asked = Some((x, y));
            hit
        });
        assert_eq!(landed, expected, "{hit:?}, owned shown: {shows_owned}");
        assert_eq!(asked, Some((100, 199)), "asked where it would land");
    }
    let straddling = Aim {
        frame: rect(1800, 100, 2200, 300),
        ..aim(true)
    };
    let off_output = Point { x: u16::MAX, y: 0 };
    let unasked = |_, _| -> Hit { panic!("nothing to ask about") };
    assert_eq!(
        pointer_target(Some(&straddling), bound, off_output, unasked),
        None,
        "the window's part on another output"
    );
    assert_eq!(pointer_target(None, bound, point, unasked), None);
}

/// A key press goes only while the window is in front, or one of its own windows is while
/// capture shows those. The shell's own shortcuts never do: a Windows logo key, Print Screen
/// (the snipping overlay), Esc while Ctrl or Alt is held (Start, Task Manager, the next window)
/// and Tab while Alt is held (the window switcher). With Shift or Ctrl alone, Esc and Tab are
/// the window's.
#[test]
fn a_key_press_reaches_only_the_window_in_front_and_never_the_shell() {
    let aim = |shows_owned| Aim {
        handle: 7,
        frame: rect(0, 0, 10, 10),
        shows_owned,
    };
    let (letter_a, escape, tab, print_screen) = (0x04, 0x29, 0x2b, 0x46);
    let (left_ctrl, left_shift, left_alt, right_ctrl, right_alt) = (0xe0, 0xe1, 0xe2, 0xe4, 0xe6);
    let admitted = |usage, held: &[u16]| {
        let is_held = |key| held.contains(&key);
        key_admitted(Some(&aim(true)), usage, is_held, || Front::Window)
    };
    assert!(admitted(letter_a, &[]));
    for (shows_owned, front, expected) in [
        (true, Front::Owned, true),
        (false, Front::Owned, false),
        (true, Front::Other, false),
    ] {
        let goes = key_admitted(Some(&aim(shows_owned)), letter_a, |_| false, || front);
        assert_eq!(goes, expected, "{front:?}, owned shown: {shows_owned}");
    }
    assert!(!key_admitted(None, letter_a, |_| false, || Front::Window));
    for shell in [0xe3, 0xe7, print_screen] {
        assert!(!admitted(shell, &[]), "{shell:#x}");
    }
    for held in [left_ctrl, right_ctrl, left_alt, right_alt] {
        assert!(!admitted(escape, &[held, left_shift]), "Esc with {held:#x}");
    }
    for held in [left_alt, right_alt] {
        assert!(!admitted(tab, &[held]), "Tab with {held:#x}");
    }
    assert!(admitted(escape, &[]));
    assert!(admitted(escape, &[left_shift]));
    assert!(admitted(tab, &[left_ctrl, left_shift]), "Ctrl+Tab");
    assert!(admitted(letter_a, &[left_alt]), "Alt+A");
}

/// A press that lands nowhere is dropped, but a release always goes: where it lands, or where
/// the pointer is when it lands nowhere, so a drag that ends over another window lets go in
/// the window and no button stays held.
#[test]
fn a_release_always_goes_and_a_press_only_where_it_lands() {
    assert_eq!(button_step(Edge::Down, true), ButtonStep::Send);
    assert_eq!(button_step(Edge::Down, false), ButtonStep::Drop);
    assert_eq!(button_step(Edge::Up, true), ButtonStep::Send);
    assert_eq!(button_step(Edge::Up, false), ButtonStep::Send);
}

/// A size the viewer asks for in points becomes pixels at the window's DPI, at most the work
/// area's, and the window keeps its top-left unless that would leave part of it outside the
/// work area.
#[test]
fn a_size_in_points_becomes_a_frame_on_the_work_area() {
    let work = rect(0, 0, 1920, 1040);
    let size = |width_pt, height_pt| Size {
        width_pt,
        height_pt,
    };
    let frame = rect(100, 50, 500, 450);
    assert_eq!(
        sized(frame, work, size(400, 300), 144),
        Some(rect(100, 50, 700, 500))
    );
    assert_eq!(
        sized(frame, work, size(1800, 300), 96),
        Some(rect(100, 50, 1900, 350))
    );
    assert_eq!(
        sized(rect(1800, 900, 1900, 1000), work, size(400, 300), 96),
        Some(rect(1520, 740, 1920, 1040)),
        "moved back onto the work area"
    );
    assert_eq!(
        sized(frame, work, size(16384, 16384), 96),
        Some(work),
        "at most the work area"
    );
    assert_eq!(sized(frame, rect(0, 0, 0, 0), size(10, 10), 96), None);
}

fn seen(frame: Rect) -> Seen {
    Seen {
        frame,
        dpi: 144,
        is_on_screen: true,
        captured: Some((600, 300)),
        title: "Notes".to_owned(),
    }
}

fn shown_state(width_pt: u16, height_pt: u16, title: &str) -> State {
    State {
        phase: Phase::Shown,
        width_pt,
        height_pt,
        scale_percent: 150,
        title_bar_pt: 0,
        title: title.to_owned(),
    }
}

fn held(state: Option<State>) -> Followed {
    Followed { shown: None, state }
}

const SECOND: Duration = Duration::from_secs(1);

/// The viewer is told the window opens, then the size capture gives in points at its scale
/// with its title, and after that only what changed: a new title, or a new size once capture
/// gives one (the window was resized). Input aims at the whole window.
#[test]
fn the_viewer_is_told_opening_then_the_window_and_only_what_changed() {
    let mut follower = Follower::new();
    assert_eq!(follower.opening(), Some(bare(Phase::Opening)));
    assert_eq!(follower.opening(), None);
    let frame = rect(300, 900, 900, 1200);
    let followed = follower.follow(SECOND, Reading::Seen(seen(frame)));
    assert_eq!(
        followed,
        Followed {
            shown: Some(frame),
            state: Some(shown_state(400, 200, "Notes")),
        }
    );
    follower.frame_encoded();
    let again = follower.follow(2 * SECOND, Reading::Seen(seen(frame)));
    assert_eq!(again.state, None, "nothing changed");
    let mut retitled = seen(frame);
    retitled.title = "é".repeat(200);
    let told = follower.follow(3 * SECOND, Reading::Seen(retitled)).state;
    assert_eq!(told, Some(shown_state(400, 200, &"é".repeat(127))));
    let mut resized = seen(rect(300, 900, 1200, 1350));
    resized.title = "é".repeat(200);
    resized.captured = Some((900, 450));
    let told = follower.follow(4 * SECOND, Reading::Seen(resized)).state;
    assert_eq!(told, Some(shown_state(600, 300, &"é".repeat(127))));
}

/// Before capture gives a picture, the viewer is told the window's own size.
#[test]
fn before_a_picture_the_viewer_is_told_the_windows_size() {
    let mut follower = Follower::new();
    let mut first = seen(rect(0, 0, 450, 300));
    first.captured = None;
    let state = follower.follow(SECOND, Reading::Seen(first)).state;
    assert_eq!(state, Some(shown_state(300, 200, "Notes")));
}

/// A window off screen (minimised, cloaked) or one that could not be read shows nothing new
/// and takes no input; once it shows again it does both again.
#[test]
fn a_window_off_screen_or_unreadable_holds_its_picture_and_takes_no_input() {
    let mut follower = Follower::new();
    let frame = rect(100, 100, 500, 400);
    follower.follow(SECOND, Reading::Seen(seen(frame)));
    follower.frame_encoded();
    let mut minimized = seen(frame);
    minimized.is_on_screen = false;
    for reading in [Reading::Seen(minimized), Reading::Unreadable] {
        assert_eq!(follower.follow(SECOND, reading), held(None));
    }
    let back = follower.follow(SECOND, Reading::Seen(seen(frame)));
    assert_eq!(back.shown, Some(frame));
}

/// A closed window, a quit application, a missing window and a capture that failed each end
/// the session once, saying why, and nothing is shown or taken after.
#[test]
fn a_window_that_ends_says_why_once_and_shows_nothing_more() {
    let frame = rect(100, 100, 500, 400);
    for (reading, reason) in [
        (Reading::Gone { has_quit: false }, EndReason::WindowClosed),
        (Reading::Gone { has_quit: true }, EndReason::AppQuit),
    ] {
        let mut follower = Follower::new();
        follower.follow(SECOND, Reading::Seen(seen(frame)));
        let ended = follower.follow(SECOND, reading);
        assert_eq!(ended, held(Some(bare(Phase::Ended(reason)))));
        assert!(follower.is_ended());
        let after = follower.follow(SECOND, Reading::Seen(seen(frame)));
        assert_eq!(after, held(None));
        assert_eq!(follower.opening(), None);
    }
    let mut follower = Follower::new();
    let ended = follower.end(EndReason::NoWindow);
    assert_eq!(ended.state, Some(bare(Phase::Ended(EndReason::NoWindow))));
    assert_eq!(follower.end(EndReason::NoWindow).state, None);
}

/// A window shown with no frame of it encoded within 8 s ends as a capture that failed; the
/// wait counts from when it first showed, not while it was minimised.
#[test]
fn a_window_shown_for_8_s_without_a_frame_ends() {
    let frame = rect(100, 100, 500, 400);
    let mut minimized = seen(frame);
    minimized.is_on_screen = false;
    let mut follower = Follower::new();
    follower.follow(Duration::ZERO, Reading::Seen(minimized));
    let start = 20 * SECOND;
    follower.follow(start, Reading::Seen(seen(frame)));
    let short = follower.follow(
        start + FIRST_FRAME_WAIT - SECOND,
        Reading::Seen(seen(frame)),
    );
    assert_eq!(short.shown, Some(frame));
    let late = follower.follow(start + FIRST_FRAME_WAIT, Reading::Seen(seen(frame)));
    let failed = Phase::Ended(EndReason::CaptureFailed);
    assert_eq!(late, held(Some(bare(failed))));
    let mut framed = Follower::new();
    framed.follow(start, Reading::Seen(seen(frame)));
    framed.frame_encoded();
    let on = framed.follow(start + 2 * FIRST_FRAME_WAIT, Reading::Seen(seen(frame)));
    assert_eq!(on.shown, Some(frame));
}

/// The RGBA rows of a PNG `encode_png_within` wrote, without the filter bytes.
fn rgba_of(png: &[u8]) -> Vec<u8> {
    let idat_len = u32::from_be_bytes(png[33..37].try_into().unwrap()) as usize;
    let mut rows = Vec::new();
    flate2::read::ZlibDecoder::new(&png[41..41 + idat_len])
        .read_to_end(&mut rows)
        .unwrap();
    let edge = u32::from_be_bytes(png[16..20].try_into().unwrap()) as usize;
    rows.chunks(edge * 4 + 1)
        .flat_map(|row| row[1..].to_vec())
        .collect()
}

/// An icon is a PNG of its edge that the wire carries; one drawn with no alpha at all is made
/// opaque, and one with alpha keeps it. Pixels that do not fill the square make none.
#[test]
fn an_icon_is_a_square_png_the_wire_carries_and_never_wholly_transparent() {
    let unmasked = [10, 20, 30, 0].repeat(64 * 64);
    let icon = icon_of(64, unmasked).unwrap();
    assert_eq!(icon.edge_px, 64);
    assert_eq!(&icon.png[16..24], &[0, 0, 0, 64, 0, 0, 0, 64]);
    assert!(rdx_input::app_window::encode_icon(&icon).is_ok());
    assert_eq!(rgba_of(&icon.png)[..4], [30, 20, 10, 255]);
    let mut alpha = [10, 20, 30, 0].repeat(32 * 32);
    alpha[3] = 128;
    let kept = rgba_of(&icon_of(32, alpha).unwrap().png);
    assert_eq!((kept[3], kept[7]), (128, 0));
    assert!(icon_of(32, vec![0; 32 * 31 * 4]).is_none());
    assert!(icon_of(0, Vec::new()).is_none());
}
