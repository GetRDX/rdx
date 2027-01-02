//! The session window's rules, without a window.

use super::args::{parse, ArgumentError, Arguments, SessionCommand, TargetArgument};
use super::display::{
    is_moved, DeviceRecovery, DisplayEvent, MonitorTrack, RecoveryStep, RETRY_AFTER_MS,
};
use super::failures::FailureLog;
use super::layout::{
    content_size, fill, fit, viewport, PictureChange, Placement, Size, SETTLE_BOUND_MS,
};
use super::lifecycle::{
    opens_fullscreen, teardown, CloseStep, Closing, Parts, Step, CLOSE_BOUND_MS,
};
use super::sound::{
    output_time_us, DeviceFact, DeviceFollow, NextStep, OutputWord, LOST_PAUSE_MS, RETRY_MS,
    STALL_MS,
};

fn arguments(words: &[&str]) -> Result<Arguments, ArgumentError> {
    parse(
        &words
            .iter()
            .map(|word| (*word).to_owned())
            .collect::<Vec<_>>(),
    )
}

fn run(target: TargetArgument, is_inside_tailscale: bool, window: Option<(u32, u32)>) -> Arguments {
    run_with_quality(target, is_inside_tailscale, window, &[])
}

fn run_with_quality(
    target: TargetArgument,
    is_inside_tailscale: bool,
    window: Option<(u32, u32)>,
    quality_arguments: &[&str],
) -> Arguments {
    Arguments::Run(SessionCommand {
        target,
        is_inside_tailscale,
        window,
        quality_arguments: quality_arguments
            .iter()
            .map(|word| (*word).to_owned())
            .collect(),
        display: None,
    })
}

/// The hand forms are the macOS app's: one device, or one LAN address, and nothing that
/// looks like a link.
#[test]
fn the_hand_forms_name_exactly_one_target() {
    let device = || TargetArgument::Tailscale("studio".to_owned());
    assert_eq!(arguments(&["studio"]), Ok(run(device(), false, None)));
    assert_eq!(
        arguments(&["--inside-tailscale", "studio", "--window", "1024x640"]),
        Ok(run(device(), true, Some((1024, 640))))
    );
    assert_eq!(
        arguments(&["--lan", "192.0.2.7"]),
        Ok(run(
            TargetArgument::Lan("192.0.2.7".to_owned()),
            false,
            None
        ))
    );
    assert_eq!(arguments(&["--version"]), Ok(Arguments::Version));
    assert_eq!(arguments(&["studio", "--help"]), Ok(Arguments::Help));

    assert_eq!(
        arguments(&[]),
        Ok(Arguments::App),
        "no arguments is the app"
    );
    assert_eq!(arguments(&["a", "b"]), Err(ArgumentError::Target));
    assert_eq!(
        arguments(&["a", "--lan", "192.0.2.7"]),
        Err(ArgumentError::Target)
    );
    assert_eq!(
        arguments(&["--lan", "192.0.2.7", "--inside-tailscale"]),
        Err(ArgumentError::LanRoute)
    );
    assert_eq!(arguments(&["--lan"]), Err(ArgumentError::MissingValue));
    assert_eq!(
        arguments(&["--lan", "192.0.2.7", "--lan", "192.0.2.8"]),
        Err(ArgumentError::Duplicate)
    );
    assert_eq!(
        arguments(&["--stats", "a"]),
        Err(ArgumentError::Unsupported)
    );
    assert_eq!(arguments(&["rdx://a"]), Err(ArgumentError::Unsupported));
    for size in [
        "479x320",
        "480x319",
        "3841x400",
        "640",
        "640x480x1",
        "ax480",
    ] {
        assert_eq!(
            arguments(&["a", "--window", size]),
            Err(ArgumentError::Window),
            "{size}"
        );
    }
}

/// The quality flags and their values go to the core in the order they were given, whatever
/// else stands between them, and none of them is taken for the target. Whether a value is in
/// its range is the core's to say.
#[test]
fn the_quality_flags_travel_with_their_values_and_are_never_the_target() {
    let device = || TargetArgument::Tailscale("studio".to_owned());
    assert_eq!(
        arguments(&[
            "--scale",
            "50",
            "studio",
            "--no-remember",
            "--window",
            "1024x640",
            "--preset",
            "sharp-text",
            "--filter",
            "sharp",
        ]),
        Ok(run_with_quality(
            device(),
            false,
            Some((1024, 640)),
            &[
                "--scale",
                "50",
                "--no-remember",
                "--preset",
                "sharp-text",
                "--filter",
                "sharp"
            ]
        ))
    );
    assert_eq!(
        arguments(&[
            "--lan",
            "192.0.2.7",
            "--quality",
            "auto",
            "--max-bitrate",
            "2.5"
        ]),
        Ok(run_with_quality(
            TargetArgument::Lan("192.0.2.7".to_owned()),
            false,
            None,
            &["--quality", "auto", "--max-bitrate", "2.5"]
        ))
    );
    // A value is not looked at here: a bad one reaches the core, which refuses it.
    assert_eq!(
        arguments(&["studio", "--priority", "9"]),
        Ok(run_with_quality(
            device(),
            false,
            None,
            &["--priority", "9"]
        ))
    );
    for flag in [
        "--quality",
        "--scale",
        "--priority",
        "--max-fps",
        "--max-bitrate",
        "--preset",
        "--filter",
    ] {
        assert_eq!(
            arguments(&["studio", flag]),
            Err(ArgumentError::MissingValue),
            "{flag}"
        );
    }
    assert_eq!(arguments(&["--no-remember", "--help"]), Ok(Arguments::Help));
}

/// `--display` is the place in the host's first list, 1 to 16, given once, and its value is
/// never taken for the target. Whether the host has that many displays is the core's to say.
#[test]
fn the_display_flag_takes_a_place_from_1_to_16_once() {
    let run_for = |target, window, display| {
        Arguments::Run(SessionCommand {
            target,
            is_inside_tailscale: false,
            window,
            quality_arguments: Vec::new(),
            display,
        })
    };
    let device = || TargetArgument::Tailscale("studio".to_owned());
    for place in 1..=16u8 {
        assert_eq!(
            arguments(&["--display", &place.to_string(), "studio"]),
            Ok(run_for(device(), None, Some(place))),
            "{place}"
        );
    }
    assert_eq!(
        arguments(&["studio", "--display", "2"]),
        Ok(run_for(device(), None, Some(2))),
        "after the target too"
    );
    assert_eq!(
        arguments(&[
            "--window",
            "1024x640",
            "--display",
            "3",
            "--lan",
            "192.0.2.7"
        ]),
        Ok(run_for(
            TargetArgument::Lan("192.0.2.7".to_owned()),
            Some((1024, 640)),
            Some(3)
        ))
    );
    for bad in [
        "0", "17", "256", "-1", "+", "+2", "02", "00", "016", "two", "1.5", "",
    ] {
        assert_eq!(
            arguments(&["studio", "--display", bad]),
            Err(ArgumentError::Display),
            "{bad:?}"
        );
    }
    assert_eq!(
        arguments(&["studio", "--display"]),
        Err(ArgumentError::MissingValue)
    );
    assert_eq!(
        arguments(&["studio", "--display", "1", "--display", "2"]),
        Err(ArgumentError::Duplicate)
    );
}

/// A launch by the CLI's bootstrap is not served by this executable yet, and must never be
/// taken for a device named `--rdx-public`.
#[test]
fn a_bootstrap_launch_is_recognised() {
    assert_eq!(
        arguments(&["--rdx-public", "socket", "nonce"]),
        Ok(Arguments::Bootstrap)
    );
    assert_eq!(
        arguments(&["--rdx-public", "socket"]),
        Err(ArgumentError::Bootstrap)
    );
}

/// `rdx update` asks an older app to quit with `--rdx-quit`, alone: that is a quit request
/// for the single instance, never a device named `--rdx-quit`, and with anything beside it
/// it is no launch at all.
#[test]
fn a_quit_request_is_recognised_alone() {
    assert_eq!(arguments(&["--rdx-quit"]), Ok(Arguments::Quit));
    for extra in [&["--rdx-quit", "studio"][..], &["studio", "--rdx-quit"]] {
        assert_eq!(
            arguments(extra),
            Err(ArgumentError::Unsupported),
            "{extra:?}"
        );
    }
}

/// A guest link's launch that found no app running starts one with `--rdx-guest-pending`,
/// which carries no link: a launch for the single instance alone, never a device of that
/// name, and with anything beside it no launch at all.
#[test]
fn a_pending_guest_launch_is_recognised_alone() {
    assert_eq!(
        arguments(&["--rdx-guest-pending"]),
        Ok(Arguments::GuestPending)
    );
    for extra in [
        &[
            "--rdx-guest-pending",
            "rdx://guest/relay.example/g/0123456789abcdef#secret",
        ][..],
        &["--rdx-guest-pending", "--rdx-guest-pending"],
        &["studio", "--rdx-guest-pending"],
    ] {
        assert_eq!(
            arguments(extra),
            Err(ArgumentError::Unsupported),
            "{extra:?}"
        );
    }
}

/// The `rdx` scheme starts the app with `--rdx-guest <link>`: that is a launch for the
/// single instance, with exactly one link and nothing beside it, never a device named
/// `--rdx-guest`; a link alone is still no argument at all.
#[test]
fn a_guest_link_launch_is_recognised_with_its_one_link() {
    let link = "rdx://guest/relay.example/g/0123456789abcdef#secret";
    assert_eq!(arguments(&["--rdx-guest", link]), Ok(Arguments::Guest));
    for wrong in [
        &["--rdx-guest"][..],
        &["--rdx-guest", link, link],
        &["--rdx-guest", link, "--window", "1024x640"],
        &["studio", "--rdx-guest", link],
    ] {
        assert!(arguments(wrong).is_err(), "{}", wrong.len());
    }
    assert_eq!(arguments(&[link]), Err(ArgumentError::Unsupported));
}

fn size(width: u32, height: u32) -> Size {
    Size { width, height }
}

/// A picture the size of the client area is shown pixel for pixel: any other scale or a
/// fraction of a pixel of offset blurs the host's text, which is what the viewport-sized
/// capture is for.
#[test]
fn a_picture_of_the_client_s_size_is_placed_pixel_for_pixel() {
    assert_eq!(
        fit(size(1920, 1080), size(1920, 1080)),
        Some(Placement {
            x: 0.0,
            y: 0.0,
            scale_x: 1.0,
            scale_y: 1.0,
            width: 1920.0,
            height: 1080.0,
        })
    );
    // Bars of an odd height: the picture still starts on a whole pixel.
    let placed = fit(size(1000, 801), size(1000, 700)).expect("a placement");
    assert_eq!((placed.scale_x, placed.scale_y, placed.x), (1.0, 1.0, 0.0));
    assert_eq!(placed.y.fract(), 0.0);
    assert!((50.0..=51.0).contains(&placed.y));
}

#[test]
fn a_picture_is_fitted_whole_and_centred() {
    let wide = fit(size(800, 800), size(1600, 800)).expect("a placement");
    assert_eq!(
        wide,
        Placement {
            x: 0.0,
            y: 200.0,
            scale_x: 0.5,
            scale_y: 0.5,
            width: 800.0,
            height: 400.0,
        }
    );
    let tall = fit(size(1200, 600), size(400, 300)).expect("a placement");
    assert_eq!(
        tall,
        Placement {
            x: 200.0,
            y: 0.0,
            scale_x: 2.0,
            scale_y: 2.0,
            width: 800.0,
            height: 600.0,
        }
    );
    assert_eq!(fit(size(0, 600), size(400, 300)), None);
    assert_eq!(fit(size(800, 600), size(400, 0)), None);
}

/// One application's window shows its picture over the whole client area: a picture whose
/// shape is a little off the window's, as whole pixels on either side make it, is stretched
/// to the window and leaves no bar.
#[test]
fn a_picture_that_fills_covers_the_client_area_with_no_bars() {
    assert_eq!(
        fill(size(1001, 751), size(2002, 1500)),
        Some(Placement {
            x: 0.0,
            y: 0.0,
            scale_x: 0.5,
            scale_y: (751.0_f64 / 1500.0) as f32,
            width: 1001.0,
            height: 751.0,
        })
    );
    assert_eq!(fill(size(0, 600), size(400, 300)), None);
    assert_eq!(fill(size(800, 600), size(400, 0)), None);
}

/// A picture a pixel or two off the client area, as the host's even capture sizes leave it,
/// is shown pixel for pixel at the top left: stretching it by that little would resample
/// every pixel and blur fine text. Up to the tolerance larger than the client, it is cropped
/// at the right and bottom.
#[test]
fn a_picture_within_a_few_pixels_of_the_client_area_is_not_stretched() {
    let unscaled = |width: f32, height: f32| {
        Some(Placement {
            x: 0.0,
            y: 0.0,
            scale_x: 1.0,
            scale_y: 1.0,
            width,
            height,
        })
    };
    assert_eq!(
        fill(size(1399, 930), size(1398, 928)),
        unscaled(1398.0, 928.0)
    );
    assert_eq!(
        fill(size(1398, 928), size(1402, 932)),
        unscaled(1402.0, 932.0)
    );
    // Five pixels off on either axis is a different shape, not rounding: stretched.
    let across = fill(size(1400, 930), size(1395, 930)).expect("a placement");
    assert_eq!((across.scale_x, across.width), (1400.0 / 1395.0, 1400.0));
    let down = fill(size(1399, 930), size(1398, 900)).expect("a placement");
    assert_eq!((down.scale_y, down.height), (930.0 / 900.0, 930.0));
}

/// The viewport is the client area in device pixels, within what the core takes.
#[test]
fn the_viewport_is_the_client_area_in_pixels() {
    assert_eq!(viewport(size(1920, 1080)), Some((1920, 1080)));
    assert_eq!(viewport(size(0, 1080)), None);
    assert_eq!(viewport(size(16385, 1080)), None);
}

/// The first window is 1280 by 800 points: at 150 % that is half as many pixels again.
#[test]
fn the_content_size_is_in_points() {
    assert_eq!(content_size((1280, 800), 96), size(1280, 800));
    assert_eq!(content_size((1280, 800), 144), size(1920, 1200));
    assert_eq!(content_size((1280, 800), 120), size(1600, 1000));
}

/// The presenter says a new picture size before the frame of that size shows. The first
/// size is placed at once, since nothing shows yet. A later one waits for the next present,
/// so that the frame still on screen is not drawn at the new frame's scale; and it does not
/// wait for ever, since a still screen brings no further frame.
#[test]
fn a_new_picture_size_takes_effect_with_the_next_present_or_after_a_bound() {
    let mut change = PictureChange::default();
    assert_eq!(change.settle(0, 0), None);
    assert_eq!(change.announced(size(800, 600), 0, 0), Some(size(800, 600)));
    assert!(!change.is_pending());

    assert_eq!(change.announced(size(1600, 1200), 100, 40), None);
    assert!(change.is_pending());
    assert_eq!(change.settle(110, 40), None);
    assert_eq!(change.settle(120, 41), Some(size(1600, 1200)));
    assert!(!change.is_pending());
    assert_eq!(change.settle(130, 42), None);

    assert_eq!(change.announced(size(640, 480), 200, 50), None);
    assert_eq!(change.settle(200 + SETTLE_BOUND_MS - 1, 50), None);
    assert_eq!(
        change.settle(200 + SETTLE_BOUND_MS, 50),
        Some(size(640, 480))
    );

    // A second size before the first took effect replaces it and keeps the first's wait.
    assert_eq!(change.announced(size(100, 100), 300, 60), None);
    assert_eq!(change.announced(size(200, 200), 310, 60), None);
    assert_eq!(
        change.settle(300 + SETTLE_BOUND_MS, 60),
        Some(size(200, 200))
    );
    // The size that is in place already is no change.
    assert_eq!(change.announced(size(200, 200), 400, 70), None);
    assert!(!change.is_pending());
}

/// What `rdx_presenter_windows_display_changed` is given: another adapter may drive the
/// window after a move to another monitor or a change of the displays, never after a change
/// of scale alone.
#[test]
fn only_a_monitor_or_display_change_may_have_moved_the_window_s_adapter() {
    assert!(!is_moved(DisplayEvent::DpiChanged));
    assert!(is_moved(DisplayEvent::MonitorChanged));
    assert!(is_moved(DisplayEvent::DisplayReconfigured));
}

#[test]
fn the_first_monitor_is_no_move_and_another_one_is() {
    let mut track = MonitorTrack::default();
    assert!(!track.seen(11));
    assert!(!track.seen(11));
    assert!(track.seen(12));
    assert!(!track.seen(12));
    assert!(track.seen(11));
}

/// After a lost device the presenter is asked for a new one at once, and again while no
/// frame shows, a bounded number of times: asking returns nothing, so only a present says
/// that it worked.
#[test]
fn a_lost_device_is_asked_for_again_a_bounded_number_of_times() {
    let mut recovery = DeviceRecovery::default();
    assert_eq!(recovery.tick(0, 10), None);
    recovery.lost(1000, 10);
    assert!(recovery.is_retrying());
    assert_eq!(recovery.tick(1000, 10), Some(RecoveryStep::AskAgain));
    let mut now = 1000;
    let mut asked = 1;
    for wait in &RETRY_AFTER_MS[..RETRY_AFTER_MS.len() - 1] {
        assert_eq!(recovery.tick(now + wait - 1, 10), None, "asked {asked}");
        now += wait;
        assert_eq!(recovery.tick(now, 10), Some(RecoveryStep::AskAgain));
        asked += 1;
    }
    assert_eq!(asked, RETRY_AFTER_MS.len());
    let last = RETRY_AFTER_MS[RETRY_AFTER_MS.len() - 1];
    assert_eq!(recovery.tick(now + last - 1, 10), None);
    assert_eq!(recovery.tick(now + last, 10), Some(RecoveryStep::GaveUp));
    assert!(!recovery.is_retrying());
    assert!(recovery.has_given_up());
    assert_eq!(recovery.tick(now + 60_000, 10), None);
    // A frame that shows after all takes the word back.
    assert_eq!(
        recovery.tick(now + 61_000, 11),
        Some(RecoveryStep::Recovered)
    );
    assert!(!recovery.has_given_up());
    assert_eq!(recovery.tick(now + 62_000, 12), None);
}

#[test]
fn a_present_ends_the_retries_and_a_later_loss_starts_them_anew() {
    let mut recovery = DeviceRecovery::default();
    recovery.lost(0, 5);
    assert_eq!(recovery.tick(0, 5), Some(RecoveryStep::AskAgain));
    assert_eq!(recovery.tick(100, 6), Some(RecoveryStep::Recovered));
    assert!(!recovery.is_retrying());
    assert_eq!(recovery.tick(10_000, 6), None);

    recovery.lost(20_000, 6);
    assert_eq!(recovery.tick(20_000, 6), Some(RecoveryStep::AskAgain));
    // The device made in answer is lost as well: the count goes on, so the bound holds.
    recovery.lost(20_100, 6);
    assert_eq!(recovery.tick(20_100, 6), None);
    assert_eq!(
        recovery.tick(20_000 + RETRY_AFTER_MS[0], 6),
        Some(RecoveryStep::AskAgain)
    );
}

fn index(steps: &[Step], step: Step) -> Option<usize> {
    steps.iter().position(|found| *found == step)
}

/// The order the frame sink's header gives: presenter close, detach, presenter destroy, and
/// the session's handle last. A detach before the close can wait on a frame that waits for
/// the window thread; a release before the detach is refused and leaks the session.
#[test]
fn a_session_s_presenter_is_taken_down_in_the_header_s_order() {
    let whole = teardown(Parts {
        has_presenter: true,
        has_port: true,
        is_window_gone: false,
    });
    assert_eq!(
        whole,
        vec![
            Step::ClosePresenter,
            Step::DetachSink,
            Step::DestroyPresenter,
            Step::ReleasePort
        ]
    );
    for has_presenter in [false, true] {
        for has_port in [false, true] {
            for is_window_gone in [false, true] {
                let parts = Parts {
                    has_presenter,
                    has_port,
                    is_window_gone,
                };
                let steps = teardown(parts);
                let at = |step| index(&steps, step);
                assert_eq!(at(Step::ClosePresenter).is_some(), has_presenter);
                assert_eq!(at(Step::DestroyPresenter).is_some(), has_presenter);
                // A handle is released only after a detach, attached or not.
                assert_eq!(at(Step::DetachSink).is_some(), has_port);
                assert_eq!(at(Step::ReleasePort).is_some(), has_port);
                // A window that went first is told to the presenter before anything else.
                assert_eq!(
                    at(Step::DisplayLost),
                    (has_presenter && is_window_gone).then_some(0),
                    "{parts:?}"
                );
                let order: Vec<usize> = [
                    Step::ClosePresenter,
                    Step::DetachSink,
                    Step::DestroyPresenter,
                    Step::ReleasePort,
                ]
                .into_iter()
                .filter_map(at)
                .collect();
                assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{parts:?}");
            }
        }
    }
}

const FINISH: CloseStep = CloseStep::Finish {
    is_timed_out: false,
};

/// Closing ends the session and waits for the core to say that it is over before the
/// presenter is taken down, but never longer than the bound; and it finishes once.
#[test]
fn closing_waits_for_the_session_s_end_within_a_bound() {
    let mut closing = Closing::default();
    assert_eq!(closing.tick(0), None);
    assert_eq!(
        closing.request(1000, true, false),
        vec![CloseStep::EndSession]
    );
    assert!(closing.is_closing());
    assert_eq!(closing.request(1500, true, false), Vec::new());
    assert_eq!(closing.tick(1000 + CLOSE_BOUND_MS - 1), None);
    assert_eq!(closing.session_over(), Some(FINISH));
    assert_eq!(closing.session_over(), None);
    assert_eq!(closing.tick(1000 + CLOSE_BOUND_MS), None);

    let mut stuck = Closing::default();
    assert_eq!(stuck.request(0, true, false), vec![CloseStep::EndSession]);
    assert_eq!(
        stuck.tick(CLOSE_BOUND_MS),
        Some(CloseStep::Finish { is_timed_out: true })
    );
    assert_eq!(stuck.session_over(), None);
}

/// A session that ended by itself leaves its window, which says why, until the person
/// closes it: the end alone finishes nothing.
#[test]
fn an_end_nobody_asked_for_leaves_the_window() {
    let mut closing = Closing::default();
    assert_eq!(closing.session_over(), None);
    assert!(!closing.is_closing());
    assert_eq!(
        closing.request(0, true, true),
        vec![CloseStep::EndSession, FINISH]
    );

    let mut never_started = Closing::default();
    assert_eq!(never_started.request(0, false, false), vec![FINISH]);
    assert_eq!(never_started.request(1, false, false), Vec::new());
}

/// The chrome fails the same way on every paint and tick, by one step or by two in turn: each
/// failure is logged once, a different one is logged, and the same one is logged again after
/// its step worked in between.
#[test]
fn a_failure_of_the_chrome_is_logged_once_until_it_changes_or_the_step_works() {
    const NO_INTERFACE: i32 = 0x8000_4002_u32 as i32;
    const ACCESS_DENIED: i32 = 0x8007_0005_u32 as i32;
    let mut log = FailureLog::default();
    let steps = [
        ("repaint", Some(NO_INTERFACE), true),
        ("repaint", Some(NO_INTERFACE), false),
        ("tick", None, false),
        ("repaint", Some(NO_INTERFACE), false),
        ("tick", Some(NO_INTERFACE), true),
        ("repaint", Some(NO_INTERFACE), false),
        ("tick", Some(NO_INTERFACE), false),
        ("repaint", Some(ACCESS_DENIED), true),
        ("repaint", None, false),
        ("repaint", Some(ACCESS_DENIED), true),
    ];
    for (index, (step, failure, is_written)) in steps.into_iter().enumerate() {
        assert_eq!(
            log.should_write(step, failure),
            is_written,
            "step {index}: {step} {failure:?}"
        );
    }
}

#[test]
fn a_desktop_session_opens_fullscreen_only_when_the_setting_says_so_and_an_app_stream_never_does() {
    assert!(opens_fullscreen(true, false, true));
    assert!(
        !opens_fullscreen(false, false, true),
        "the setting is Window"
    );
    assert!(
        !opens_fullscreen(true, true, true),
        "one application's window has no fullscreen"
    );
    assert!(
        !opens_fullscreen(true, false, false),
        "a later picture of the same window, after Try Again, leaves fullscreen as it is"
    );
}

/// Feeds the facts in turn and checks each one's word and next step.
fn follow(steps: &[(DeviceFact, Option<OutputWord>, NextStep)]) {
    let mut follow = DeviceFollow::default();
    for (index, (fact, word, next)) in steps.iter().enumerate() {
        assert_eq!(follow.on(*fact), (*word, *next), "step {index}: {fact:?}");
    }
}

/// A computer with no output device is an output that is stopped, never one that failed, so
/// the session goes on and the core says there is no output; it is tried again by itself and
/// at the devices' notice, and a device that comes later plays.
#[test]
fn a_computer_without_an_output_device_says_stopped_and_plays_once_one_comes() {
    let wait = NextStep::Wait { ms: RETRY_MS };
    follow(&[
        (DeviceFact::NoDevice, Some(OutputWord::Stopped), wait),
        (DeviceFact::WaitOver, None, NextStep::Open),
        (DeviceFact::NoDevice, None, wait),
        (DeviceFact::Changed, None, NextStep::Open),
        (
            DeviceFact::Opened,
            Some(OutputWord::Started),
            NextStep::Play,
        ),
    ]);
}

/// A change of the default output while sound plays says stopped, opens the new default and
/// says started once it plays, as the macOS app tells the core of a device change.
#[test]
fn a_change_of_the_default_output_restarts_the_sound_on_the_new_one() {
    follow(&[
        (
            DeviceFact::Opened,
            Some(OutputWord::Started),
            NextStep::Play,
        ),
        (
            DeviceFact::Changed,
            Some(OutputWord::Stopped),
            NextStep::Open,
        ),
        (
            DeviceFact::Opened,
            Some(OutputWord::Started),
            NextStep::Play,
        ),
    ]);
}

/// A device that refuses to open says failed once, is tried again by itself and says nothing
/// new while it goes on refusing; once it opens it says started. A device that stops taking
/// sound mid-stream says stopped and is opened again after a pause, and one gone with it
/// leaves the output stopped.
#[test]
fn a_refusing_or_lost_device_is_tried_again_and_each_change_is_said_once() {
    let wait = NextStep::Wait { ms: RETRY_MS };
    follow(&[
        (DeviceFact::Refused, Some(OutputWord::Failed), wait),
        (DeviceFact::WaitOver, None, NextStep::Open),
        (DeviceFact::Refused, None, wait),
        (DeviceFact::WaitOver, None, NextStep::Open),
        (
            DeviceFact::Opened,
            Some(OutputWord::Started),
            NextStep::Play,
        ),
        (
            DeviceFact::Lost { played_ms: 10_000 },
            Some(OutputWord::Stopped),
            NextStep::Wait { ms: LOST_PAUSE_MS },
        ),
        (DeviceFact::WaitOver, None, NextStep::Open),
        (DeviceFact::NoDevice, None, wait),
    ]);
}

/// A device that opens and fails at once is opened again after the short pause twice, then
/// only every 3 s, so the output does not say started and stopped several times a second for
/// good; a play that lasts past the stall time shows the device works and earns the short
/// pause again.
#[test]
fn a_device_that_fails_as_soon_as_it_opens_is_tried_again_slowly() {
    let quick = DeviceFact::Lost { played_ms: 5 };
    let pause = NextStep::Wait { ms: LOST_PAUSE_MS };
    let retry = NextStep::Wait { ms: RETRY_MS };
    let opened = (
        DeviceFact::Opened,
        Some(OutputWord::Started),
        NextStep::Play,
    );
    let stopped = Some(OutputWord::Stopped);
    let long = DeviceFact::Lost {
        played_ms: u64::from(STALL_MS) + 1,
    };
    follow(&[
        opened,
        (quick, stopped, pause),
        (DeviceFact::WaitOver, None, NextStep::Open),
        opened,
        (quick, stopped, pause),
        (DeviceFact::WaitOver, None, NextStep::Open),
        opened,
        (quick, stopped, retry),
        (DeviceFact::WaitOver, None, NextStep::Open),
        opened,
        (quick, stopped, retry),
        (DeviceFact::WaitOver, None, NextStep::Open),
        opened,
        (long, stopped, pause),
        (DeviceFact::WaitOver, None, NextStep::Open),
        opened,
        (quick, stopped, pause),
    ]);
}

/// The first frame written reaches the device after the frames it still holds, at 48 kHz,
/// and after the stream's latency, which WASAPI counts in 100 ns.
#[test]
fn a_frame_written_now_reaches_the_device_after_what_it_holds_and_its_latency() {
    assert_eq!(output_time_us(1_000_000, 0, 0), 1_000_000);
    assert_eq!(output_time_us(1_000_000, 480, 0), 1_010_000, "480 frames");
    assert_eq!(
        output_time_us(1_000_000, 960, 100_000),
        1_030_000,
        "20 ms held and 10 ms of latency"
    );
}

#[test]
fn scale_modes_place_fit_actual_and_fill_with_exact_pointer_inverse() {
    use super::layout::place_for_mode;
    use crate::input::pointer::{wire_point, Rect};
    use rdx_app_chrome::model::ScaleMode;

    let client = Size {
        width: 1000,
        height: 1000,
    };
    let picture = Size {
        width: 1920,
        height: 1080,
    };

    let fitted = place_for_mode(client, picture, ScaleMode::Fit).unwrap();
    assert_eq!(fitted, fit(client, picture).unwrap());

    let actual = place_for_mode(client, picture, ScaleMode::ActualSize).unwrap();
    assert_eq!(actual.scale_x, 1.0);
    assert_eq!(actual.scale_y, 1.0);
    assert_eq!(actual.x, -460.0);
    assert_eq!(actual.y, -40.0);
    let actual_rect = Rect {
        x: f64::from(actual.x),
        y: f64::from(actual.y),
        width: f64::from(actual.width),
        height: f64::from(actual.height),
    };
    assert_eq!(
        wire_point(actual_rect, 500.0, 500.0, false),
        Some((32768, 32768))
    );

    let filled = place_for_mode(client, picture, ScaleMode::Fill).unwrap();
    assert!((filled.height - 1000.0).abs() < 0.01);
    assert!((filled.width - (1920.0 * 1000.0 / 1080.0)).abs() < 0.1);
    assert!(filled.x < 0.0);
    assert_eq!(filled.y, 0.0);
    let filled_rect = Rect {
        x: f64::from(filled.x),
        y: f64::from(filled.y),
        width: f64::from(filled.width),
        height: f64::from(filled.height),
    };
    let (fx, fy) = wire_point(filled_rect, 500.0, 500.0, false).unwrap();
    assert!(fx.abs_diff(32768) <= 4);
    assert_eq!(fy, 32768);

    let exact_client = Size {
        width: 1080,
        height: 1080,
    };
    let exact_fill = place_for_mode(exact_client, picture, ScaleMode::Fill).unwrap();
    let exact_rect = Rect {
        x: f64::from(exact_fill.x),
        y: f64::from(exact_fill.y),
        width: f64::from(exact_fill.width),
        height: f64::from(exact_fill.height),
    };
    assert_eq!(
        wire_point(exact_rect, 540.0, 540.0, false),
        Some((32768, 32768))
    );
}
