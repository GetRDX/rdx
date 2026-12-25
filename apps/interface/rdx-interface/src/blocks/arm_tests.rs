//! The armed block's rules on every surface that draws hub blocks: the keyboard goes to its
//! Cancel as it appears, back to its first press as it goes, and stays in it as it moves; the
//! keyboard leaving it while it stands sends its Cancel once; what a look change, a tab pressed
//! again and a password edit send; and which blocks the now mark folds together.

use super::rules::{
    Fold, Held, Place, Refocus, arm_shown, cancel_of, drawing_refocus, ends_in_arm, is_still_in,
    left_arm, now_fold, standing_cancel, stops,
};
use rdx_app_chrome::hub::{Act, Armed, Block, Control, HostArm, Tone};

fn button(act: Act, enabled: bool) -> Control {
    Control::Button {
        act,
        label: "Press".into(),
        is_accent: false,
        enabled,
        hint: None,
        spoken: None,
    }
}

fn accent(act: Act, enabled: bool) -> Control {
    Control::Button {
        act,
        label: "Press".into(),
        is_accent: true,
        enabled,
        hint: None,
        spoken: None,
    }
}

fn hero() -> Block {
    Block::Hero {
        title: "This Mac is hosting".into(),
        body: "In the background.".into(),
    }
}

fn said() -> Block {
    Block::Paragraph {
        text: "Saved.".into(),
        tone: Tone::Secondary,
    }
}

fn armed(cancel: Act, second: Act, is_settled: bool) -> Block {
    Block::Armed(Box::new(Armed {
        question: "Stop hosting?".into(),
        effect: "Whoever is connected is disconnected.".into(),
        announcement: "Stop hosting. Whoever is connected is disconnected.".into(),
        controls: [button(cancel, true), accent(second, is_settled)],
    }))
}

fn host_armed(target: &HostArm, is_settled: bool) -> Block {
    armed(
        Act::CancelHostArm,
        Act::ConfirmHost(target.clone()),
        is_settled,
    )
}

/// A saved pairing's card: Rename, then Forget…'s first press.
fn pairing_card(forget: &HostArm, can_arm: bool) -> Block {
    Block::Card {
        title: "Placeholder phone".into(),
        spoken_title: None,
        note: None,
        state: None,
        controls: vec![
            button(Act::RenamePairing("v1".into()), true),
            button(Act::ArmHost(forget.clone()), can_arm),
        ],
    }
}

fn place(block: usize, control: usize) -> Place {
    Place {
        block,
        control,
        option: 0,
    }
}

/// The keyboard on the `stop`th stop of `blocks`.
fn on(blocks: &[Block], stop: usize) -> Held {
    Held::Control(stops(blocks)[stop].key.clone())
}

fn forget() -> HostArm {
    HostArm::Forget("v1".into())
}

/// An arm that appears takes the keyboard to its Cancel, from whatever of the surface held it:
/// the first press its block replaced, a first press that stays drawn beside it, or a field
/// Enter armed from. Nothing moves where nothing of the surface held the keyboard.
#[test]
fn an_arm_that_appears_takes_the_keyboard_to_its_cancel() {
    let stop = HostArm::StopHosting;
    let lead = [
        hero(),
        Block::Buttons(vec![accent(Act::ArmHost(stop.clone()), true)]),
    ];
    let armed_lead = [hero(), host_armed(&stop, false)];
    let arm = arm_shown(&armed_lead);
    let now = stops(&armed_lead);
    assert_eq!(
        drawing_refocus(Some(&on(&lead, 0)), None, arm.as_ref(), &now, None),
        Some(Refocus::To(place(1, 0))),
        "the block took the place of its first press"
    );
    assert_eq!(
        drawing_refocus(None, None, arm.as_ref(), &now, None),
        None,
        "nothing of the surface held the keyboard"
    );
    assert_eq!(
        drawing_refocus(Some(&Held::Field), None, arm.as_ref(), &now, None),
        Some(Refocus::To(place(1, 0))),
        "Enter in a password field armed it"
    );

    let card = pairing_card(&forget(), true);
    let before = [card.clone()];
    let after = [card.clone(), host_armed(&forget(), false)];
    assert_eq!(
        drawing_refocus(
            Some(&on(&before, 1)),
            None,
            arm_shown(&after).as_ref(),
            &stops(&after),
            None
        ),
        Some(Refocus::To(place(1, 0))),
        "Forget… stays on its card, the block comes after it"
    );

    // Another arm in place of the one the keyboard was in: the new one's Cancel.
    let reset = HostArm::ResetQuality("h1".into());
    let other = [card, host_armed(&reset, false)];
    assert_eq!(
        drawing_refocus(
            Some(&on(&after, 2)),
            arm_shown(&after).as_ref(),
            arm_shown(&other).as_ref(),
            &stops(&other),
            None
        ),
        Some(Refocus::To(place(1, 0)))
    );
}

/// An arm that goes while the keyboard is in it (cancelled, fired or run out) gives the keyboard
/// back to its first press where that is drawn and enabled, else to the surface's last resort:
/// a fired act leaves its first press waiting. The keyboard elsewhere stays where it is.
#[test]
fn an_arm_that_goes_gives_the_keyboard_back_to_its_first_press() {
    let shown = [pairing_card(&forget(), true), host_armed(&forget(), true)];
    let before = arm_shown(&shown);
    let cancelled = [pairing_card(&forget(), true)];
    let fired = [pairing_card(&forget(), false)];
    for in_arm in [2, 3] {
        let held = on(&shown, in_arm);
        assert_eq!(
            drawing_refocus(Some(&held), before.as_ref(), None, &stops(&cancelled), None),
            Some(Refocus::To(place(0, 1))),
            "from stop {in_arm}"
        );
        assert_eq!(
            drawing_refocus(Some(&held), before.as_ref(), None, &stops(&fired), None),
            Some(Refocus::LastResort),
            "from stop {in_arm}"
        );
    }
    assert_eq!(
        drawing_refocus(
            Some(&on(&shown, 0)),
            before.as_ref(),
            None,
            &stops(&cancelled),
            None
        ),
        Some(Refocus::Stays),
        "Rename held it"
    );

    // Restart Hosting's arm stood in place of its row; its first press is its own arm button.
    let restart = [said(), Block::Buttons(vec![button(Act::ArmRestart, true)])];
    let armed_restart = [said(), armed(Act::CancelRestart, Act::ConfirmRestart, true)];
    assert_eq!(
        drawing_refocus(
            Some(&on(&armed_restart, 1)),
            arm_shown(&armed_restart).as_ref(),
            None,
            &stops(&restart),
            None
        ),
        Some(Refocus::To(place(1, 0)))
    );
}

/// An arm that still stands at another place (a line the hub put above it) keeps the keyboard
/// on the same control of it.
#[test]
fn an_arm_that_moves_keeps_the_keyboard_on_the_same_control() {
    let stop = HostArm::StopHosting;
    let before = [hero(), host_armed(&stop, true)];
    let after = [said(), hero(), host_armed(&stop, true)];
    for control in [0, 1] {
        assert_eq!(
            drawing_refocus(
                Some(&on(&before, control)),
                arm_shown(&before).as_ref(),
                arm_shown(&after).as_ref(),
                &stops(&after),
                None
            ),
            Some(Refocus::To(place(2, control)))
        );
    }
}

/// The keyboard leaving a standing arm, however it went (Tab, a click, code), sends its Cancel,
/// once: not while it stays in the block, not for an arm that went or was replaced, not while
/// nothing holds the keyboard, and not for an arm it never was in.
#[test]
fn the_keyboard_leaving_a_standing_arm_sends_its_cancel_once() {
    let shown = [pairing_card(&forget(), true), host_armed(&forget(), true)];
    let arm = arm_shown(&shown);
    let arm = arm.as_ref();
    // The arm appeared and the drawing put the keyboard on its Cancel.
    let is_in = ends_in_arm(Some(&Refocus::To(place(1, 0))), Some(place(0, 1)), arm);
    assert!(is_in);
    let was_in = is_in.then_some(arm).flatten();
    assert_eq!(
        left_arm(was_in, false, arm, true),
        Some(Act::CancelHostArm),
        "Tab took it to the next card"
    );
    // That drawing left the keyboard outside; the next, before the hub has heard, sends nothing.
    let is_in = ends_in_arm(Some(&Refocus::Stays), Some(place(0, 0)), arm);
    assert!(!is_in);
    assert_eq!(
        left_arm(is_in.then_some(arm).flatten(), false, arm, true),
        None
    );

    assert_eq!(left_arm(was_in, true, arm, true), None, "still in it");
    assert_eq!(left_arm(was_in, false, None, true), None, "the arm went");
    let other = [
        pairing_card(&forget(), true),
        host_armed(&HostArm::StopHosting, true),
    ];
    assert_eq!(
        left_arm(was_in, false, arm_shown(&other).as_ref(), true),
        None,
        "another arm stands"
    );
    assert_eq!(
        left_arm(was_in, false, arm, false),
        None,
        "nothing holds it"
    );
    assert_eq!(left_arm(None, false, arm, true), None, "never in it");

    assert!(
        ends_in_arm(Some(&Refocus::Stays), Some(place(1, 1)), arm),
        "it stayed on the second press"
    );
    assert!(!ends_in_arm(
        Some(&Refocus::LastResort),
        Some(place(1, 0)),
        arm
    ));
    assert!(!ends_in_arm(None, None, arm));
}

/// A look change and the page's tab pressed again send the Cancel of the arm that stands,
/// Restart Hosting's or a host act's, and nothing where none stands.
#[test]
fn what_takes_a_standing_arm_away_sends_its_own_cancel() {
    let host = [hero(), host_armed(&HostArm::StopHosting, true)];
    let restart = [armed(Act::CancelRestart, Act::ConfirmRestart, true)];
    assert_eq!(cancel_of(&host), Some(Act::CancelHostArm));
    assert_eq!(cancel_of(&restart), Some(Act::CancelRestart));
    assert_eq!(cancel_of(&[hero(), said()]), None);
}

/// The now block holds the surface's first Hero and the row of buttons or the armed block right
/// after it; anything else after the Hero stays a block of its own, a later Hero is not folded,
/// and a surface with no Hero folds nothing.
#[test]
fn the_now_block_holds_the_first_hero_and_the_row_or_arm_after_it() {
    let row = Block::Buttons(vec![accent(Act::StartHosting, true)]);
    assert_eq!(
        now_fold(&[said(), hero(), row.clone(), said()]),
        Some(Fold {
            hero: 1,
            with: Some(2)
        })
    );
    assert_eq!(
        now_fold(&[hero(), host_armed(&HostArm::StopHosting, false), hero()]),
        Some(Fold {
            hero: 0,
            with: Some(1)
        })
    );
    assert_eq!(
        now_fold(&[hero(), said(), row]),
        Some(Fold {
            hero: 0,
            with: None
        })
    );
    assert_eq!(
        now_fold(&[said(), Block::Loading("Checking…".into())]),
        None
    );
}

/// A first press that stays drawn beside its arm (Forget… on its card, Set Password… in its
/// row), pressed again, re-arms (the hub's contract): the keyboard moving onto it by that press
/// is not leaving the arm, so no Cancel goes, and the re-armed block takes the keyboard to its
/// Cancel as a fresh arm does. The keyboard merely moved onto it (Tab, Shift-Tab) still leaves.
#[test]
fn a_first_press_pressed_beside_its_arm_re_arms_it() {
    let first = Act::ArmHost(forget());
    let shown = [pairing_card(&forget(), true), host_armed(&forget(), true)];
    // The re-armed block: its second press waits for the settle again.
    let rearmed = [pairing_card(&forget(), true), host_armed(&forget(), false)];
    let (before, arm) = (arm_shown(&shown), arm_shown(&rearmed));
    let held = on(&shown, 1);
    let Held::Control(on_forget) = &held else {
        unreachable!("a control")
    };
    assert!(
        is_still_in(Some(on_forget), before.as_ref(), arm.as_ref(), Some(&first)),
        "pressed: still in it"
    );
    assert_eq!(
        drawing_refocus(
            Some(&held),
            before.as_ref(),
            arm.as_ref(),
            &stops(&rearmed),
            Some(&first)
        ),
        Some(Refocus::To(place(1, 0))),
        "the re-armed block's Cancel"
    );

    assert!(
        !is_still_in(Some(on_forget), before.as_ref(), arm.as_ref(), None),
        "moved onto it, not pressed: it left"
    );
    assert_eq!(
        drawing_refocus(
            Some(&held),
            before.as_ref(),
            arm.as_ref(),
            &stops(&rearmed),
            None
        ),
        Some(Refocus::Stays)
    );
    let other = Act::ArmHost(HostArm::StopHosting);
    assert!(
        !is_still_in(Some(on_forget), before.as_ref(), arm.as_ref(), Some(&other)),
        "another arm's first press"
    );
}

/// The Cancel deferred to the next frame goes only to the arm that still stands, and only as
/// that arm's own Cancel: a block whose first control is anything else gets nothing.
#[test]
fn a_deferred_cancel_sends_only_a_standing_arms_own_cancel() {
    let stop = Act::ConfirmHost(HostArm::StopHosting);
    let host = [hero(), host_armed(&HostArm::StopHosting, true)];
    let restart = [armed(Act::CancelRestart, Act::ConfirmRestart, true)];
    assert_eq!(standing_cancel(&host, &stop), Some(Act::CancelHostArm));
    assert_eq!(
        standing_cancel(&restart, &Act::ConfirmRestart),
        Some(Act::CancelRestart)
    );
    assert_eq!(
        standing_cancel(&host, &Act::ConfirmRestart),
        None,
        "another arm"
    );
    assert_eq!(standing_cancel(&[hero()], &stop), None, "the arm went");
    let odd = [armed(Act::StopHosting, stop.clone(), true)];
    assert_eq!(standing_cancel(&odd, &stop), None, "no Cancel at its place");
}
