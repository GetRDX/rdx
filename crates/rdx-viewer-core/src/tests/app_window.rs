//! One application's window against a host end in process (the app-stream design): a
//! session started for an application asks for `app-window`, names the application once,
//! reports the window the host describes, sends the sizes asked for settled and spaced, and
//! ends with the host's reason. A host that leaves the feature out shows nothing. The
//! application's icon reaches the shell as a PNG the core wrote from the host's.

use super::host::{Command, Host, HostOptions};
use super::{pair, wait_for, Root, Shell, Viewer};
use crate::facade::*;
use rdx_input::app_window::{encode_icon, encode_state, EndReason, Icon, Phase, Size, State};
use rdx_session::FEATURE_APP_WINDOW;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

const APP: &str = "com.apple.TextEdit";

fn host(is_app_window: bool) -> Host {
    let mut options = HostOptions::default();
    if is_app_window {
        options.features.push(FEATURE_APP_WINDOW);
    }
    Host::start(options)
}

fn shell(root: &Root) -> Shell {
    Shell {
        root: root.0.to_str().unwrap().to_owned(),
        lines: Arc::default(),
        has_interface: AtomicBool::new(true),
        observation: None,
        clipboard: None,
        settings: None,
        is_metered: AtomicBool::new(false),
    }
}

/// Joins `host` for `app`'s window.
fn join_app(host: &Host, app: Option<&str>) -> Viewer {
    let root = Root::new("viewer");
    pair(&root, host.route);
    let shell = shell(&root);
    let options = StartOptions {
        app: app.map(str::to_owned),
        ..StartOptions::default()
    };
    Viewer::start_with(root, host, shell, options, |_| {})
}

fn shown(width_pt: u16, height_pt: u16, title: &str) -> State {
    State {
        phase: Phase::Shown,
        width_pt,
        height_pt,
        scale_percent: 200,
        title_bar_pt: 28,
        title: title.to_owned(),
    }
}

/// The application goes out once, the window's state comes back through the facade, sizes go
/// out once they held still and the newest wins, and the host's end of the window ends the
/// session with its reason.
#[test]
fn an_app_session_names_the_app_reports_its_window_and_ends_with_it() {
    let host = host(true);
    let viewer = join_app(&host, Some(APP));
    assert!(
        viewer.session.is_app_stream(),
        "known before the host says anything"
    );
    viewer.seen.wait_for_state(SessionState::Presenting);
    wait_for("the APP_OPEN", || !host.seen.app_opens().is_empty());
    assert_eq!(host.seen.app_opens(), [APP]);

    host.send(Command::Control(
        encode_state(&shown(1200, 800, "Notes")).unwrap(),
    ));
    let expected = AppWindow {
        phase: AppWindowPhase::Shown,
        width_pt: 1200,
        height_pt: 800,
        scale_percent: 200,
        title_bar_pt: 28,
        title: "Notes".to_owned(),
    };
    wait_for("the window's state", || {
        viewer.session.app_window().as_ref() == Some(&expected)
    });
    if cfg!(not(feature = "bindings")) {
        let told = viewer.seen.app_windows.lock().unwrap().clone();
        assert_eq!(told.last(), Some(&expected));
    }

    assert_eq!(
        viewer.session.request_app_window_size(0, 700),
        Err(AppWindowError::InvalidSize)
    );
    viewer.session.request_app_window_size(900, 600).unwrap();
    viewer.session.request_app_window_size(1000, 700).unwrap();
    wait_for("a size", || !host.seen.app_sizes().is_empty());
    // A second would have gone by now, and the size asked for again goes no more.
    viewer.session.request_app_window_size(1000, 700).unwrap();
    std::thread::sleep(Duration::from_millis(900));
    let sizes: Vec<_> = host
        .seen
        .app_sizes()
        .iter()
        .map(|(_, size)| *size)
        .collect();
    let newest = Size {
        width_pt: 1000,
        height_pt: 700,
    };
    assert_eq!(sizes, [newest], "the newest size, once");
    assert_eq!(host.seen.app_opens(), [APP], "the application went once");

    let ended = State {
        phase: Phase::Ended(EndReason::WindowClosed),
        ..shown(1000, 700, "")
    };
    host.send(Command::Control(encode_state(&ended).unwrap()));
    let over = SessionState::Ended {
        reason: EndedReason::HostEnded,
    };
    viewer.seen.wait_for_state(over);
    assert_eq!(
        viewer.session.told().as_deref(),
        Some(rdx_words::stream::WINDOW_CLOSED)
    );
    let window = viewer.session.app_window().unwrap();
    assert_eq!(
        window.phase,
        AppWindowPhase::Ended {
            reason: AppWindowEnd::WindowClosed
        }
    );
    // The window's title is the person's and goes into no log line.
    assert!(viewer.lines().iter().all(|line| !line.contains("Notes")));
}

/// A session for an application on a host that leaves `app-window` out fails before anything
/// of the desktop is shown, and the application is never named to it. A session for no
/// application asks for nothing of it, and a name that is no bundle identifier starts nothing.
#[test]
fn a_host_without_app_window_shows_nothing_and_a_desktop_session_has_no_window() {
    let host = host(false);
    let viewer = join_app(&host, Some(APP));
    let reason = FailReason::AppWindowUnavailable;
    viewer.seen.wait_for_state(SessionState::Failed { reason });
    assert!(!viewer.seen.states().contains(&SessionState::Presenting));
    assert_eq!(
        viewer.session.told().as_deref(),
        Some(rdx_words::stream::SESSION_UNSUPPORTED)
    );
    assert!(host.seen.app_opens().is_empty());
    drop(viewer);
    // A host pairs with a code once, so the desktop session joins another; one host runs at a
    // time.
    drop(host);
    let host = self::host(false);
    let desktop = join_app(&host, None);
    desktop.seen.wait_for_state(SessionState::Presenting);
    assert_eq!(desktop.session.app_window(), None);
    assert!(!desktop.session.is_app_stream());
    assert_eq!(
        desktop.session.request_app_window_size(800, 600),
        Err(AppWindowError::NotStreaming)
    );

    let root = Root::new("viewer");
    let options = StartOptions {
        app: Some("com.example/../x".to_owned()),
        ..StartOptions::default()
    };
    let started = ViewerSession::start(
        Target::lan(host.route.to_string()),
        options,
        Arc::new(shell(&root)),
        desktop.seen.clone(),
    );
    assert_eq!(started.err(), Some(StartError::InvalidTarget));
}

/// The pixels of an `width` by `height` picture that compresses badly, so that its PNG takes
/// more than one chunk.
fn noise(width: u32, height: u32) -> Vec<u8> {
    let mut seed = 0x2545_f491_u32;
    (0..width * height * 4)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect()
}

fn png_of(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(rgba).unwrap();
    writer.finish().unwrap();
    png
}

/// The size and RGBA pixels of a PNG.
fn pixels_of(png: &[u8]) -> ((u32, u32), Vec<u8>) {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let frame = reader.next_frame(&mut pixels).unwrap();
    assert_eq!(frame.color_type, png::ColorType::Rgba);
    pixels.truncate(frame.buffer_size());
    ((frame.width, frame.height), pixels)
}

fn send_icon(host: &Host, png: Vec<u8>, edge_px: u16) {
    for chunk in encode_icon(&Icon { png, edge_px }).unwrap() {
        host.send(Command::Control(chunk));
    }
}

/// The host's icon, in as many chunks as it takes, reaches the shell as a PNG of the same
/// pixels. A picture that cannot be read is not shown and the session goes on; the one after
/// it is shown. Which pictures are read is `app_window::icon_png`'s.
#[test]
fn the_icon_the_host_sends_reaches_the_shell_as_its_pixels() {
    let host = host(true);
    let viewer = join_app(&host, Some(APP));
    assert_eq!(viewer.session.app_stream_id().as_deref(), Some(APP));
    viewer.seen.wait_for_state(SessionState::Presenting);
    host.send(Command::Control(
        encode_state(&shown(1200, 800, "Notes")).unwrap(),
    ));

    let mut broken = png_of(64, 64, &noise(64, 64));
    let at = broken.len() / 2;
    broken[at] ^= 0xff;
    send_icon(&host, broken, 64);
    // States are read in order with the icons: once this one shows, none of those did.
    host.send(Command::Control(
        encode_state(&shown(1000, 700, "Notes")).unwrap(),
    ));
    wait_for("the state after the icons", || {
        viewer.session.app_window().map(|window| window.width_pt) == Some(1000)
    });
    assert_eq!(viewer.session.app_window_icon(), None);

    let rgba = noise(64, 64);
    let sent = png_of(64, 64, &rgba);
    assert!(
        sent.len() > rdx_input::app_window::ICON_CHUNK_BYTES,
        "two chunks"
    );
    send_icon(&host, sent, 64);
    wait_for("the icon", || viewer.session.app_window_icon().is_some());
    let shown_png = viewer.session.app_window_icon().unwrap();
    assert_eq!(pixels_of(&shown_png), ((64, 64), rgba));
    assert!(viewer
        .seen
        .states()
        .iter()
        .all(|state| !matches!(state, SessionState::Failed { .. })));
}

/// The first icon the host sends is the one shown: a later one, however well formed, does
/// not replace it.
#[test]
fn a_second_icon_does_not_replace_the_first() {
    let host = host(true);
    let viewer = join_app(&host, Some(APP));
    viewer.seen.wait_for_state(SessionState::Presenting);
    host.send(Command::Control(
        encode_state(&shown(1200, 800, "Notes")).unwrap(),
    ));
    let first = noise(32, 32);
    send_icon(&host, png_of(32, 32, &first), 32);
    wait_for("the icon", || viewer.session.app_window_icon().is_some());

    let second: Vec<u8> = first.iter().map(|byte| !byte).collect();
    send_icon(&host, png_of(32, 32, &second), 32);
    // States are read in order with the icons: once this one shows, the second was read.
    host.send(Command::Control(
        encode_state(&shown(1000, 700, "Notes")).unwrap(),
    ));
    wait_for("the state after the icons", || {
        viewer.session.app_window().map(|window| window.width_pt) == Some(1000)
    });
    let shown_png = viewer.session.app_window_icon().unwrap();
    assert_eq!(pixels_of(&shown_png), ((32, 32), first));
}

/// A chunk of an icon that does not follow the one before it is no message this viewer reads:
/// the session fails, as for any malformed window message. A session for no application has no
/// icon and no application.
#[test]
fn an_icon_chunk_out_of_order_fails_the_session() {
    let host = host(true);
    let viewer = join_app(&host, Some(APP));
    viewer.seen.wait_for_state(SessionState::Presenting);
    let chunks = encode_icon(&Icon {
        png: png_of(64, 64, &noise(64, 64)),
        edge_px: 64,
    })
    .unwrap();
    host.send(Command::Control(chunks[1].clone()));
    viewer.seen.wait_for_state(SessionState::Failed {
        reason: FailReason::Protocol,
    });
    assert_eq!(viewer.session.app_window_icon(), None);
    drop(viewer);
    drop(host);

    let host = self::host(true);
    let desktop = join_app(&host, None);
    desktop.seen.wait_for_state(SessionState::Presenting);
    assert_eq!(desktop.session.app_stream_id(), None);
    assert_eq!(desktop.session.app_window_icon(), None);
}
