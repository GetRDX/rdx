//! The guest window's rules, without a window.

use super::*;

fn size(width: u32, height: u32) -> Size {
    Size { width, height }
}

fn pixel(x: u16, y: u16) -> Pixel {
    Pixel { x, y }
}

/// A 200 by 100 picture in a 400 by 400 client area: drawn at twice its size, 400 by 200,
/// with bars of 100 pixels above and below.
fn barred() -> PictureLayout {
    PictureLayout::new(size(400, 400), size(200, 100)).expect("both have an area")
}

/// The pointer is read where the picture is drawn: the bars hold no pixel, the picture's
/// corners are its first and last pixels, and a point on the far edge of the drawn picture
/// is already outside it.
#[test]
fn the_pointer_is_read_in_the_pictures_pixels_where_it_is_drawn() {
    let layout = barred();
    assert_eq!(layout.pixel((0, 100), false), Some(pixel(0, 0)));
    assert_eq!(layout.pixel((399, 299), false), Some(pixel(199, 99)));
    assert_eq!(layout.pixel((201, 151), false), Some(pixel(100, 25)));
    for outside in [(0, 99), (0, 300), (400, 150), (-1, 150)] {
        assert_eq!(layout.pixel(outside, false), None, "{outside:?}");
    }
    assert_eq!(layout.pixel((-50, 50), true), Some(pixel(0, 0)));
    assert_eq!(layout.pixel((900, 900), true), Some(pixel(199, 99)));
    assert_eq!(layout.pixel((200, 900), true), Some(pixel(100, 99)));
    assert_eq!(PictureLayout::new(size(0, 400), size(200, 100)), None);
}

/// A press outside the picture is not the host's, and its release is not sent either.
#[test]
fn a_press_in_the_bars_sends_nothing_and_holds_nothing() {
    let layout = barred();
    let mut gesture = PointerGesture::default();
    assert_eq!(gesture.pressed((10, 50), &layout), None);
    assert!(!gesture.is_held());
    assert_eq!(gesture.released((10, 150), Some(&layout)), None);
    assert_eq!(gesture.capture_lost(), None);
    assert_eq!(
        gesture.moved((10, 50), &layout, true),
        None,
        "a move in the bars with nothing held"
    );
}

/// The pointer moves the host's only from the window the person works in, as the macOS
/// window tracks it only while key: passing over a window in the background sends nothing.
/// A button held there is followed whatever window is in front.
#[test]
fn an_unheld_move_over_a_window_in_the_background_sends_nothing() {
    let layout = barred();
    let mut gesture = PointerGesture::default();
    assert_eq!(gesture.moved((201, 151), &layout, false), None);
    assert_eq!(
        gesture.moved((201, 151), &layout, true),
        Some(PointerSend {
            pixel: pixel(100, 25),
            is_down: false
        })
    );
    gesture.pressed((201, 151), &layout);
    assert_eq!(
        gesture.moved((399, 299), &layout, false),
        Some(PointerSend {
            pixel: pixel(199, 99),
            is_down: true
        }),
        "a held button is followed"
    );
}

/// A button held in the picture is followed to its edge outside it and let go there: the host
/// is never left with a button down, and the release is sent once.
#[test]
fn a_held_button_is_followed_to_the_edge_and_always_released_once() {
    let layout = barred();
    let mut gesture = PointerGesture::default();
    let down = |x, y| {
        Some(PointerSend {
            pixel: pixel(x, y),
            is_down: true,
        })
    };
    let up = |x, y| {
        Some(PointerSend {
            pixel: pixel(x, y),
            is_down: false,
        })
    };
    assert_eq!(gesture.pressed((201, 151), &layout), down(100, 25));
    assert!(gesture.is_held());
    assert_eq!(
        gesture.pressed((399, 299), &layout),
        None,
        "a second press while held"
    );
    assert_eq!(gesture.moved((-30, 151), &layout, true), down(0, 25));
    assert_eq!(gesture.released((-30, 999), Some(&layout)), up(0, 99));
    assert!(!gesture.is_held());
    assert_eq!(gesture.released((201, 151), Some(&layout)), None);
    assert_eq!(gesture.capture_lost(), None);
    assert_eq!(
        gesture.moved((201, 151), &layout, true),
        Some(PointerSend {
            pixel: pixel(100, 25),
            is_down: false
        })
    );
}

/// The capture taken away while the button is held (another window, a system dialog) lets
/// the button go where the pointer was last, once.
#[test]
fn a_lost_capture_releases_the_button_where_it_was_last() {
    let layout = barred();
    let mut gesture = PointerGesture::default();
    gesture.pressed((201, 151), &layout);
    gesture.moved((399, 299), &layout, true);
    assert_eq!(
        gesture.capture_lost(),
        Some(PointerSend {
            pixel: pixel(199, 99),
            is_down: false
        })
    );
    assert_eq!(gesture.capture_lost(), None);
    assert_eq!(gesture.released((201, 151), Some(&layout)), None);
}

/// The video is the picture from the first frame presented in an attempt until that attempt
/// ends. A decode alone does not make it the picture at once: the presenter's surface keeps
/// the frame an earlier attempt drew until it draws one of this attempt. The size is the
/// decoded frame's.
#[test]
fn the_video_is_the_picture_only_between_a_presented_frame_and_the_end_of_its_attempt() {
    let mut watch = VideoWatch::default();
    assert!(!watch.decoded(1920, 1080, 0), "before any attempt");
    assert!(!watch.presented(), "before any attempt");
    assert!(!watch.view().is_decoded);
    watch.began(1);
    assert!(
        watch.decoded(1920, 1080, 10),
        "decoded: placed, not drawn yet"
    );
    assert!(!watch.view().is_shown);
    assert!(watch.presented());
    assert_eq!(
        watch.view(),
        VideoView {
            is_shown: true,
            is_decoded: true,
            size: Some(size(1920, 1080))
        }
    );
    assert!(!watch.presented(), "the next frame changes nothing");
    assert!(
        !watch.decoded(1920, 1080, 20),
        "the same size again changes nothing"
    );
    assert!(watch.decoded(1280, 720, 30), "another size");
    assert!(watch.ended());
    assert!(!watch.view().is_shown && !watch.view().is_decoded);
    assert!(
        !watch.presented(),
        "a frame of the ended attempt drawn late"
    );
    assert!(!watch.tick(1_000), "nor a bound of the ended attempt");
    assert!(!watch.view().is_shown);
    assert!(!watch.ended(), "nothing was shown");
    watch.began(2);
    assert!(
        !watch.presented(),
        "drawn before a frame of this attempt was decoded"
    );
    assert!(
        !watch.tick(5_000),
        "no decode of this attempt to count from"
    );
    assert!(watch.decoded(1280, 720, 5_000));
    assert!(watch.presented());
    assert!(watch.view().is_shown);
}

/// The presenter may report no present (its statistics come late or not at all), so a frame
/// decoded in an attempt counts as the picture once the core's bound for that has passed
/// since the attempt's first decode, whichever of the two comes first; a later decode does
/// not move the bound.
#[test]
fn a_decode_is_the_picture_after_the_cores_bound_when_no_present_is_reported() {
    let mut watch = VideoWatch::default();
    watch.began(1);
    assert_eq!(watch.due_ms(), None, "nothing decoded");
    watch.decoded(1920, 1080, 1_000);
    watch.decoded(1920, 1080, 1_030);
    assert_eq!(watch.due_ms(), Some(1_000 + DECODED_SHOWN_MS));
    assert!(!watch.tick(1_000 + DECODED_SHOWN_MS - 1));
    assert!(!watch.view().is_shown);
    assert!(watch.tick(1_000 + DECODED_SHOWN_MS));
    assert!(watch.view().is_shown);
    assert_eq!(watch.due_ms(), None, "shown: nothing to wait for");
    assert!(!watch.presented(), "already the picture");
    watch.ended();
    assert_eq!(watch.due_ms(), None);
}

/// The pointer is read in the pixels of what the person sees: the video's while it is the
/// picture, the JPEG picture's otherwise, which may be another size.
#[test]
fn the_pointer_is_read_in_the_video_s_pixels_while_the_video_shows() {
    let mut shown = Shown::default();
    assert_eq!(shown.pointer_picture(), None);
    shown.jpeg(size(1920, 1080));
    let video = VideoView {
        is_shown: true,
        is_decoded: true,
        size: Some(size(2560, 1440)),
    };
    shown.video(video);
    assert!(!shown.is_jpeg_shown());
    assert_eq!(shown.pointer_picture(), Some(size(2560, 1440)));
    shown.video(VideoView {
        is_shown: false,
        ..video
    });
    assert!(shown.is_jpeg_shown());
    assert_eq!(shown.pointer_picture(), Some(size(1920, 1080)));
}

/// The video's visual stands where the picture is from the first frame decoded in an attempt,
/// under the JPEG picture until the video is the picture, and outside the client area before
/// that and once the attempt ended: what the presenter's surface still holds of an earlier
/// attempt, of another size or shape than the JPEG picture, never shows in its bars.
#[test]
fn the_video_stands_in_the_client_area_only_once_its_attempt_decoded_a_frame() {
    let client = size(1600, 1000);
    let mut shown = Shown::default();
    shown.jpeg(size(1920, 1080));
    let is_outside = |shown: &Shown| {
        let placement = shown.video_placement(client).expect("a client area");
        placement.x >= 1600.0 || placement.y >= 1000.0
    };
    assert!(is_outside(&shown), "nothing of the video yet");
    let stale = VideoView {
        is_shown: false,
        is_decoded: false,
        size: Some(size(1280, 1024)),
    };
    shown.video(stale);
    assert!(is_outside(&shown), "a size of an earlier attempt");
    shown.video(VideoView {
        is_decoded: true,
        ..stale
    });
    assert_eq!(shown.video_placement(client), fit(client, size(1280, 1024)));
    assert!(shown.is_jpeg_shown(), "decoded, under the JPEG picture");
    shown.video(VideoView {
        is_shown: true,
        is_decoded: true,
        ..stale
    });
    assert_eq!(shown.video_placement(client), fit(client, size(1280, 1024)));
    shown.video(stale);
    assert!(is_outside(&shown), "its attempt ended");
}
/// The card says that the session is connecting from the core's first word until the first
/// picture shows, and after that only how the session ended; a word of connecting that comes
/// late does not bring it back.
#[test]
fn the_card_says_connecting_until_the_first_picture_and_then_only_the_end() {
    let mut card = Card::default();
    assert_eq!(card, Card::Opening);
    assert!(card.connecting());
    assert_eq!(card, Card::Connecting);
    assert!(!card.connecting(), "connected: still connecting");
    assert!(card.showing());
    assert_eq!(card, Card::Showing);
    assert!(!card.connecting());
    assert!(!card.showing());
    assert!(card.reconnecting());
    assert_eq!(card, Card::Reconnecting);
    assert!(
        !card.connecting(),
        "fresh handshake retains recovery status"
    );
    assert!(!card.reconnecting());
    assert!(card.showing(), "a fresh picture ends recovery status");
    assert!(card.ended("over".into()));
    assert_eq!(card, Card::Ended("over".into()));
    assert!(!card.showing());
    assert!(!card.reconnecting());
    assert!(!card.ended("again".into()));
    assert_eq!(card, Card::Ended("over".into()));
    let mut refused = Card::default();
    refused.connecting();
    assert!(refused.ended("refused".into()), "an end before any picture");
    assert!(!refused.connecting());
    assert_eq!(refused, Card::Ended("refused".into()));
}

/// Pictures do not queue for the window: the newest waits in place of the older ones, the
/// states keep their order, and one message stands for all of it until it is taken. What a
/// newer picture replaced is handed back, to be dropped outside the caller's lock.
#[test]
fn the_newest_picture_waits_alone_and_one_message_stands_for_everything() {
    let mut waiting: Waiting<&str, u32, &str> = Waiting::default();
    assert!(waiting.state("connected").is_due);
    assert!(!waiting.picture(1).is_due);
    let second = waiting.picture(2);
    assert!(!second.is_due);
    assert_eq!(second.left, Some(1));
    assert!(!waiting.changed());
    assert!(!waiting.state("showing").is_due);
    assert!(!waiting.sound("unavailable").is_due);
    assert!(!waiting.state("reconnecting").is_due);
    assert!(!waiting.state("connecting").is_due);
    assert!(!waiting.sound("no-output").is_due);
    assert!(!waiting.picture(3).is_due);
    assert_eq!(waiting.picture(4).left, Some(3));
    assert_eq!(
        waiting.take().updates,
        [
            Update::State("connected"),
            Update::Picture(2),
            Update::State("showing"),
            Update::Sound("unavailable"),
            Update::State("reconnecting"),
            Update::State("connecting"),
            Update::Sound("no-output"),
            Update::Picture(4),
        ]
    );
    assert!(waiting.changed(), "after the take, a message again");
    waiting.not_posted();
    assert!(waiting.state("ended").is_due, "a failed post is retried");
}

/// A window that is gone keeps nothing the core's threads tell it, and posts nothing: what
/// waited and what comes later are handed back to be dropped.
#[test]
fn a_shut_window_keeps_nothing_and_is_sent_nothing() {
    let mut waiting: Waiting<&str, u32, &str> = Waiting::default();
    waiting.picture(1);
    waiting.state("connected");
    let waited = waiting.shut();
    assert_eq!(
        waited.updates,
        [Update::Picture(1), Update::State("connected")]
    );
    waiting.not_posted();
    let later = waiting.picture(2);
    assert!(!later.is_due);
    assert_eq!(later.left, Some(2));
    assert_eq!(waiting.state("ended").left, Some("ended"));
    assert_eq!(waiting.sound("playing").left, Some("playing"));
    assert!(!waiting.changed());
    let taken = waiting.take();
    assert!(taken.updates.is_empty());
}

/// The sound's output opens at the session's first word that is not `Unavailable`, once,
/// and stops when the sound is `Unavailable` again, as the macOS guest window's does: the
/// words between open nothing, and a failure of the sound is not the session's end.
#[test]
fn the_sound_opens_once_at_the_first_word_and_stops_when_unavailable() {
    let mut watch = SoundWatch::default();
    assert_eq!(watch.heard(SoundState::Unavailable), SoundStep::Stop);
    assert!(!watch.is_open());
    assert_eq!(watch.heard(SoundState::NoOutput), SoundStep::Start);
    assert!(watch.is_open());
    for state in [
        SoundState::Idle,
        SoundState::Playing,
        SoundState::HostOff,
        SoundState::HostPaused,
        SoundState::Failed,
        SoundState::NoOutput,
    ] {
        assert_eq!(watch.heard(state), SoundStep::Nothing, "{state:?}");
        assert!(watch.is_open(), "{state:?}");
    }
    assert_eq!(watch.heard(SoundState::Unavailable), SoundStep::Stop);
    assert!(!watch.is_open());
    assert_eq!(
        watch.heard(SoundState::Playing),
        SoundStep::Nothing,
        "an attempt's output opens once"
    );
    watch.prepare();
    assert!(!watch.is_open());
    assert_eq!(watch.heard(SoundState::NoOutput), SoundStep::Start);
    assert_eq!(watch.heard(SoundState::Playing), SoundStep::Nothing);
}

#[test]
fn the_mute_switch_flips_only_while_the_sound_stands_and_keeps_its_intent() {
    let mut switch = MuteSwitch::default();
    assert_eq!(switch.toggle(false), None, "no sound stands to mute");
    assert!(!switch.is_muted());
    assert_eq!(switch.toggle(true), Some(true));
    assert!(switch.is_muted());
    assert_eq!(switch.toggle(true), Some(false));
    assert_eq!(switch.toggle(true), Some(true));
    assert_eq!(
        switch.toggle(false),
        None,
        "recovery has no output to toggle"
    );
    assert!(switch.is_muted(), "recovery retains mute intent");
    assert_eq!(switch.toggle(true), Some(false));
}

/// Guest microphone capture starts only when the session enters `Starting` or `Active`, stops on
/// `Off`/error/pause/`Unavailable`, and always returns to default-OFF on `prepare()` across a
/// reconnect.
#[test]
fn guest_mic_watch_defaults_off_and_tracks_capture_lifecycle() {
    let mut watch = GuestMicWatch::default();
    assert_eq!(watch.state(), GuestMicState::Unavailable);
    assert!(!watch.is_capturing());
    assert_eq!(watch.toggle_request(), None);

    assert_eq!(watch.heard(GuestMicState::Off), GuestMicStep::Nothing);
    assert_eq!(watch.state(), GuestMicState::Off);
    assert!(!watch.is_capturing());
    assert_eq!(watch.toggle_request(), Some(true));

    assert_eq!(watch.heard(GuestMicState::Starting), GuestMicStep::Start);
    assert!(watch.is_capturing());
    assert_eq!(watch.heard(GuestMicState::Active), GuestMicStep::Nothing);
    assert!(watch.state().is_active());
    assert_eq!(watch.toggle_request(), Some(false));

    assert_eq!(watch.heard(GuestMicState::Paused), GuestMicStep::Stop);
    assert!(!watch.is_capturing());
    assert_eq!(watch.heard(GuestMicState::Starting), GuestMicStep::Start);
    assert_eq!(
        watch.heard(GuestMicState::PermissionDenied),
        GuestMicStep::Stop
    );
    assert!(!watch.is_capturing());

    // HostOff and DriverMissing are offered (for status visibility) but cannot be toggled on.
    for blocked in [
        GuestMicState::HostOff,
        GuestMicState::DriverMissing,
        GuestMicState::Disallowed,
    ] {
        watch.heard(blocked);
        assert_eq!(watch.state(), blocked, "{blocked:?}");
        assert_eq!(watch.toggle_request(), None, "{blocked:?}");
    }

    // Reconnect reset always returns to Unavailable / OFF.
    watch.heard(GuestMicState::Active);
    assert!(watch.is_capturing());
    watch.prepare();
    assert_eq!(watch.state(), GuestMicState::Unavailable);
    assert!(!watch.is_capturing());

    // Waiting mailbox queues mic updates in order and refuses after shut.
    let mut waiting: Waiting<&str, u32, &str, GuestMicState> = Waiting::default();
    assert!(waiting.mic(GuestMicState::Off).is_due);
    assert!(!waiting.mic(GuestMicState::Active).is_due);
    assert_eq!(
        waiting.take().updates,
        [
            Update::Mic(GuestMicState::Off),
            Update::Mic(GuestMicState::Active),
        ]
    );
    waiting.shut();
    assert_eq!(
        waiting.mic(GuestMicState::Off).left,
        Some(GuestMicState::Off)
    );
}
