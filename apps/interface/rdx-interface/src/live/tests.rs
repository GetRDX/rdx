//! A live region's words against the keyboard's moves: what is heard, and when.

use super::{HeldLines, HeldWords, KEYBOARD_SETTLE, Moment, Speak};
use std::time::{Duration, Instant};

const EXPIRED: &str = "The pairing code expired. Show a new code to pair a device.";
const QUESTION: &str = "Revoke this guest link? Choose Revoke Now within 20 seconds.";

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// `after` past a keyboard move at `moved`.
fn at(moved: Instant, after: Duration) -> Moment {
    Moment {
        moved: Some(moved),
        now: moved + after,
    }
}

/// Issue 710: an arm's question that reached VoiceOver a drawing after the keyboard went to its
/// Cancel was lost behind "Cancel, button" in 3 of 13 arms. New words wait until the keyboard
/// has been still for the whole settle, and say how long is left, so the owner is woken then.
#[test]
fn new_words_wait_out_the_settle_after_the_keyboard_last_moved() {
    let moved = Instant::now();
    let mut held = HeldWords::default();
    assert_eq!(
        held.speak(Some(QUESTION), at(moved, Duration::ZERO)),
        Speak::Later(KEYBOARD_SETTLE),
        "the drawing that moves the keyboard"
    );
    assert_eq!(
        held.speak(Some(QUESTION), at(moved, ms(300))),
        Speak::Later(KEYBOARD_SETTLE - ms(300)),
        "a drawing or two later, as the reader still says the focus move"
    );
    assert_eq!(
        held.speak(Some(QUESTION), at(moved, KEYBOARD_SETTLE)),
        Speak::Now,
        "settled"
    );
}

/// Words that come long after the last move (the Appearance "not saved" line, with no move at
/// all) are said in the drawing that shows them.
#[test]
fn new_words_after_the_settle_or_with_no_move_are_said_at_once() {
    let moved = Instant::now();
    let mut held = HeldWords::default();
    assert_eq!(
        held.speak(Some(EXPIRED), at(moved, KEYBOARD_SETTLE + ms(1))),
        Speak::Now
    );
    let mut never_moved = HeldWords::default();
    assert_eq!(
        never_moved.speak(
            Some(EXPIRED),
            Moment {
                moved: None,
                now: moved,
            }
        ),
        Speak::Now
    );
}

/// Once given, words stay given: the keyboard moving again (Tab out of a sheet, an arrow) must
/// not take them out of the tree, or a reader would hear them again as they came back. None
/// clears them, so words that went and came back are new again and wait like any new words.
#[test]
fn words_given_stay_given_while_the_keyboard_moves_and_none_clears_them() {
    let moved = Instant::now();
    let mut held = HeldWords::default();
    assert_eq!(
        held.speak(Some(EXPIRED), at(moved, KEYBOARD_SETTLE)),
        Speak::Now
    );
    let moved_again = moved + KEYBOARD_SETTLE + ms(50);
    assert_eq!(
        held.speak(Some(EXPIRED), at(moved_again, Duration::ZERO)),
        Speak::Now,
        "already given"
    );
    assert_eq!(
        held.speak(None, at(moved_again, Duration::ZERO)),
        Speak::Now,
        "no region"
    );
    assert_eq!(
        held.speak(Some(EXPIRED), at(moved_again, ms(100))),
        Speak::Later(KEYBOARD_SETTLE - ms(100)),
        "words that went and came back are new again"
    );
}

/// Words that change while they wait are the ones given once the keyboard settles: the region
/// never says words it no longer draws.
#[test]
fn words_that_change_while_held_are_the_ones_given_later() {
    let moved = Instant::now();
    let mut held = HeldWords::default();
    assert_eq!(
        held.speak(Some("Working…"), at(moved, ms(100))),
        Speak::Later(KEYBOARD_SETTLE - ms(100))
    );
    assert_eq!(
        held.speak(Some(EXPIRED), at(moved, ms(400))),
        Speak::Later(KEYBOARD_SETTLE - ms(400))
    );
    assert_eq!(
        held.speak(Some(EXPIRED), at(moved, KEYBOARD_SETTLE)),
        Speak::Now
    );
    assert_eq!(
        held.speak(Some("Working…"), at(moved, KEYBOARD_SETTLE + ms(10))),
        Speak::Now,
        "settled: other words are said at once"
    );
}

/// Several lines of one surface (a block's failure paragraphs, the Computers rows' join lines)
/// are each held as one region is: a new line waits out the settle and says how long, then is
/// given; its words stay given while it stands; new words at the same key wait again; a key the
/// drawing no longer draws is forgotten, so its line is new again when it comes back. Each key
/// decides alone.
#[test]
fn each_keyed_line_is_held_by_itself_and_forgotten_when_it_goes() {
    let moved = Instant::now();
    let mut lines = HeldLines::default();
    let judged = lines.speak([("row-a", EXPIRED)], at(moved, ms(200)));
    assert_eq!(
        judged.of(&"row-a"),
        Some(&Speak::Later(KEYBOARD_SETTLE - ms(200)))
    );
    assert_eq!(judged.wake(), Speak::Later(KEYBOARD_SETTLE - ms(200)));

    let judged = lines.speak([("row-a", EXPIRED)], at(moved, KEYBOARD_SETTLE));
    assert_eq!(judged.of(&"row-a"), Some(&Speak::Now), "settled: given");
    assert_eq!(judged.wake(), Speak::Now, "nothing waits");

    let moved = moved + KEYBOARD_SETTLE + ms(50);
    let judged = lines.speak(
        [("row-a", EXPIRED), ("row-b", QUESTION)],
        at(moved, ms(100)),
    );
    assert_eq!(judged.of(&"row-a"), Some(&Speak::Now), "already given");
    assert_eq!(
        judged.of(&"row-b"),
        Some(&Speak::Later(KEYBOARD_SETTLE - ms(100))),
        "another key's line is new"
    );
    assert_eq!(judged.of(&"row-c"), None, "not drawn");
    assert_eq!(judged.wake(), Speak::Later(KEYBOARD_SETTLE - ms(100)));

    let judged = lines.speak([("row-a", QUESTION)], at(moved, ms(200)));
    assert_eq!(
        judged.of(&"row-a"),
        Some(&Speak::Later(KEYBOARD_SETTLE - ms(200))),
        "new words at the same key wait again"
    );
    let judged = lines.speak([("row-a", QUESTION)], at(moved, KEYBOARD_SETTLE));
    assert_eq!(judged.of(&"row-a"), Some(&Speak::Now));

    let moved = moved + KEYBOARD_SETTLE + ms(50);
    lines.speak(std::iter::empty(), at(moved, ms(10)));
    let judged = lines.speak([("row-a", QUESTION)], at(moved, ms(20)));
    assert_eq!(
        judged.of(&"row-a"),
        Some(&Speak::Later(KEYBOARD_SETTLE - ms(20))),
        "a line that went and came back is new again"
    );
}
