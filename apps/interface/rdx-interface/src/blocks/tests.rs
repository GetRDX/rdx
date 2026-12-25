//! The renderer's rules that outlive one drawing: which control keeps focus across a redraw and
//! where focus goes when it went away, what a press sends to the hub, when a pairing code is told
//! drawn, and how a code is spoken.

use super::failures::FailureWords;
use super::rules::{
    CodeTelling, Dispatch, Place, Refocus, arrow_choice, dispatch, enter_presses, focus_after,
    pressed_act, refocus, stops,
};
use crate::a11y::spelled;
use crate::kit::Voice;
use crate::live::{KEYBOARD_SETTLE, Moment, Speak};
use rdx_app_chrome::hub::{Act, Armed, Block, Control, Field, HostArm, Progress, Tone};
use std::collections::HashMap;
use std::time::Instant;
use zeroize::Zeroizing;

fn card(controls: Vec<Control>) -> Block {
    Block::Card {
        title: "LAN hosting".into(),
        spoken_title: None,
        note: None,
        state: None,
        controls,
    }
}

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

fn switch(on: bool, enabled: bool) -> Control {
    Control::Switch {
        act: Act::Lan(on),
        on,
        enabled,
    }
}

fn menu(selected: usize) -> Control {
    Control::Menu {
        act: Act::GuestDuration(selected),
        items: vec!["1 hour".into(), "1 day".into(), "1 week".into()],
        selected,
        enabled: true,
    }
}

fn code(code: &str) -> Block {
    Block::Code {
        code: code.into(),
        note: "Type it on the other device.".into(),
        invitation: Some(Zeroizing::new(format!("RDX://PAIR/1/{code}"))),
    }
}

fn place(block: usize, control: usize) -> Place {
    Place {
        block,
        control,
        option: 0,
    }
}

#[test]
fn a_switch_that_turned_is_the_same_control_so_it_keeps_focus() {
    // The hub's switch carries its state in its act, and is disabled while its change runs.
    let before = stops(&[card(vec![switch(false, true)])]);
    let after = stops(&[card(vec![switch(true, false)])]);
    assert_eq!(before[0].key, after[0].key);

    let other = stops(&[card(vec![button(Act::StartHosting, true)])]);
    assert_ne!(
        before[0].key, other[0].key,
        "another control at the same place"
    );
}

#[test]
fn a_replaced_block_hands_focus_to_its_first_enabled_control() {
    let heading = Block::Heading("This computer".into());
    let before = [heading.clone(), card(vec![button(Act::StartHosting, true)])];
    let after = [
        heading,
        Block::Progress {
            title: "Couldn't start hosting".into(),
            note: None,
            state: Progress::Failed,
            details: Vec::new(),
            expanded: false,
            controls: vec![
                button(Act::DismissChange, false),
                button(Act::StartHosting, true),
            ],
        },
    ];
    let lost = stops(&before)[0].key.clone();
    let now = stops(&after);
    assert!(
        now.iter().all(|stop| stop.key != lost),
        "the pressed control went away"
    );
    assert_eq!(focus_after(lost.place, &now), Some(place(1, 1)));

    // The control that went stood second: the enabled one at or after its place takes the
    // keyboard (Retry, not Dismiss before it), else the block's first enabled one. A menu
    // gives it to its choice.
    let failed = |controls| Block::Progress {
        title: "Couldn't start hosting".into(),
        note: None,
        state: Progress::Failed,
        details: Vec::new(),
        expanded: false,
        controls,
    };
    let retry_pressed = place(0, 1);
    let both = stops(&[failed(vec![
        button(Act::DismissChange, true),
        button(Act::StartHosting, true),
    ])]);
    assert_eq!(focus_after(retry_pressed, &both), Some(place(0, 1)));
    let one = stops(&[failed(vec![button(Act::DismissChange, true)])]);
    assert_eq!(focus_after(retry_pressed, &one), Some(place(0, 0)));
    let chosen = stops(&[card(vec![menu(2)])]);
    assert_eq!(
        focus_after(place(0, 0), &chosen),
        Some(Place {
            block: 0,
            control: 0,
            option: 2
        })
    );
}

/// A menu is one Tab stop, its choice, as a radio group is; every choice keeps its handle.
#[test]
fn only_a_menus_choice_is_a_tab_stop() {
    let shown = stops(&[card(vec![menu(1), button(Act::CreateLink, true)])]);
    let tab_stops: Vec<(usize, usize)> = shown
        .iter()
        .filter(|stop| stop.is_tab_stop)
        .map(|stop| (stop.key.place.control, stop.key.place.option))
        .collect();
    assert_eq!(tab_stops, vec![(0, 1), (1, 0)]);
    assert_eq!(shown.len(), 4, "every choice is still a control");
    let disabled = stops(&[card(vec![Control::Menu {
        act: Act::GuestDuration(0),
        items: vec!["1 hour".into(), "1 day".into()],
        selected: 0,
        enabled: false,
    }])]);
    assert!(disabled.iter().all(|stop| !stop.is_tab_stop));
}

/// The arrow keys move among a menu's choices, wrapping at either end, as a radio group's do.
#[test]
fn the_arrows_move_to_the_neighbouring_choice_and_wrap() {
    let cases = [
        ("down", 0, Some(1)),
        ("right", 1, Some(2)),
        ("down", 2, Some(0)),
        ("up", 0, Some(2)),
        ("left", 2, Some(1)),
        ("enter", 1, None),
        ("a", 1, None),
    ];
    for (key, at, to) in cases {
        assert_eq!(arrow_choice(key, at, 3), to, "{key} at {at}");
    }
    assert_eq!(arrow_choice("down", 0, 0), None, "no choices");
}

#[test]
fn focus_goes_to_the_heading_where_no_enabled_control_stands() {
    let paragraph = Block::Paragraph {
        text: "Starting…".into(),
        tone: Tone::Secondary,
    };
    let disabled = card(vec![button(Act::StartHosting, false)]);
    let below = [
        paragraph.clone(),
        card(vec![button(Act::StopHosting, true)]),
    ];
    assert_eq!(focus_after(place(0, 0), &stops(&below)), None);
    assert_eq!(focus_after(place(0, 0), &stops(&[disabled])), None);
    assert_eq!(focus_after(place(3, 0), &stops(&below)), None);
}

#[test]
fn a_press_sends_the_act_the_control_stands_for() {
    let cases = [
        (switch(false, true), 0, Some(Dispatch::Act(Act::Lan(true)))),
        (switch(true, true), 0, Some(Dispatch::Act(Act::Lan(false)))),
        (switch(true, false), 0, None),
        (menu(0), 2, Some(Dispatch::Act(Act::GuestDuration(2)))),
        (menu(1), 1, None),
        (menu(0), 3, None),
        (
            button(Act::ShowCode, true),
            0,
            Some(Dispatch::Act(Act::ShowCode)),
        ),
        (button(Act::ShowCode, false), 0, None),
        // These two save what their fields hold, which `HubRunner::act` ignores.
        (
            button(Act::SetPassword, true),
            0,
            Some(Dispatch::SetPassword),
        ),
        (button(Act::SaveRename, true), 0, Some(Dispatch::SaveRename)),
        (
            button(Act::ArmHost(HostArm::StopHosting), true),
            0,
            Some(Dispatch::Act(Act::ArmHost(HostArm::StopHosting))),
        ),
        (
            button(Act::ConfirmHost(HostArm::StopHosting), true),
            0,
            Some(Dispatch::Act(Act::ConfirmHost(HostArm::StopHosting))),
        ),
    ];
    for (control, option, sent) in cases {
        assert_eq!(dispatch(&control, option), sent, "{control:?} at {option}");
    }
}

/// The surface's owner hears of every press, as the act the press stands for, whichever of
/// the runner's calls takes it: This PC's told line goes with each.
#[test]
fn every_press_is_heard_as_its_act() {
    let stop = HostArm::StopHosting;
    let cases = [
        (switch(false, true), 0, Act::Lan(true)),
        (menu(0), 2, Act::GuestDuration(2)),
        (button(Act::ShowCode, true), 0, Act::ShowCode),
        (button(Act::SetPassword, true), 0, Act::SetPassword),
        (button(Act::SaveRename, true), 0, Act::SaveRename),
        (
            button(Act::ArmHost(stop.clone()), true),
            0,
            Act::ArmHost(stop.clone()),
        ),
        (
            button(Act::ConfirmHost(stop.clone()), true),
            0,
            Act::ConfirmHost(stop),
        ),
    ];
    for (control, option, act) in cases {
        let sent = dispatch(&control, option).expect("an enabled control");
        assert_eq!(
            pressed_act(&control, &sent),
            &act,
            "{control:?} at {option}"
        );
    }
}

#[test]
fn each_pairing_code_is_told_drawn_once() {
    let mut telling = CodeTelling::default();
    let told = |telling: &mut CodeTelling, blocks: &[Block]| {
        telling.code_to_tell(blocks).map(|code| code.to_string())
    };
    assert_eq!(
        told(&mut telling, &[code("ABCD-EFGH")]).as_deref(),
        Some("ABCD-EFGH")
    );
    assert_eq!(told(&mut telling, &[code("ABCD-EFGH")]), None);
    // A drawing without the code, then with it again: still told only once.
    assert_eq!(told(&mut telling, &[]), None);
    assert_eq!(told(&mut telling, &[code("ABCD-EFGH")]), None);
    assert_eq!(
        told(&mut telling, &[code("JKMN-PQRS")]).as_deref(),
        Some("JKMN-PQRS")
    );
    assert_eq!(told(&mut telling, &[code("")]), None);
}

#[test]
fn a_code_is_spoken_character_by_character() {
    assert_eq!(spelled("ABCD-EFGH"), "A B C D, E F G H");
    assert_eq!(spelled("AB2"), "A B 2");
    assert_eq!(spelled("-AB-"), "A B");
    assert_eq!(spelled(""), "");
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

fn field(field: Field) -> Block {
    Block::Field {
        field,
        label: "Email".into(),
    }
}

/// Enter in a field presses the enabled accent button of the first row of buttons after it,
/// across a paragraph or another field; a row with none presses nothing, however many rows
/// follow, and so does a field that is not drawn.
#[test]
fn enter_presses_the_accent_button_of_the_first_row_after_its_field() {
    let account = [
        field(Field::Email),
        Block::Buttons(vec![accent(Act::SendCode, true)]),
        Block::Paragraph {
            text: "A code was sent.".into(),
            tone: Tone::Body,
        },
        field(Field::Code),
        Block::Buttons(vec![
            button(Act::OtherEmail, true),
            accent(Act::SignIn, false),
            accent(Act::WelcomeNext, true),
        ]),
        Block::Buttons(vec![accent(Act::WelcomeDone, true)]),
    ];
    let pressed = |blocks: &[Block], at: Field| {
        enter_presses(blocks, at).and_then(|control| dispatch(control, 0))
    };
    assert_eq!(
        pressed(&account, Field::Email),
        Some(Dispatch::Act(Act::SendCode))
    );
    assert_eq!(
        pressed(&account, Field::Code),
        Some(Dispatch::Act(Act::WelcomeNext)),
        "the first enabled accent one of its row"
    );
    assert_eq!(pressed(&account, Field::Password), None, "not drawn");

    let password = [
        field(Field::Password),
        field(Field::PasswordAgain),
        Block::Buttons(vec![
            button(Act::CancelPassword, true),
            accent(Act::SetPassword, true),
        ]),
    ];
    assert_eq!(
        pressed(&password, Field::Password),
        Some(Dispatch::SetPassword)
    );
    assert_eq!(
        pressed(&password, Field::PasswordAgain),
        Some(Dispatch::SetPassword)
    );

    let no_accent = [
        field(Field::PairingName),
        Block::Buttons(vec![button(Act::CancelRename, true)]),
        Block::Buttons(vec![accent(Act::SaveRename, true)]),
    ];
    assert_eq!(pressed(&no_accent, Field::PairingName), None);
}

/// The code sheet's buttons under a code: Reset Pairing Attempts, Done, New Code.
fn code_buttons(can_ask: bool) -> Block {
    Block::Buttons(vec![
        button(Act::ResetAttempts, can_ask),
        button(Act::HideCode, true),
        accent(Act::ShowCode, can_ask),
    ])
}

/// A drawing that still draws the control holding the keyboard (disabled too) leaves it there;
/// one that lets it go, as a code that expires takes Done with it, moves it by `focus_after`,
/// or to the surface's own last resort where the block at its place has no control to take it.
#[test]
fn a_drawing_that_drops_the_focused_control_moves_the_keyboard() {
    let with_code = [code("ABCD-EFGH"), code_buttons(true)];
    let done = stops(&with_code)[1].key.clone();
    assert_eq!(refocus(&done, &stops(&with_code)), Refocus::Stays);
    let asking = [code("ABCD-EFGH"), code_buttons(false)];
    assert_eq!(
        refocus(&done, &stops(&asking)),
        Refocus::Stays,
        "New Code pressed: Done is still drawn"
    );
    let expired = Block::Buttons(vec![
        button(Act::ResetAttempts, true),
        accent(Act::ShowCode, true),
    ]);
    assert_eq!(
        refocus(&done, &stops(std::slice::from_ref(&expired))),
        Refocus::LastResort
    );
    let refused = [
        Block::Paragraph {
            text: "The code could not be shown.".into(),
            tone: Tone::Failure,
        },
        expired,
    ];
    assert_eq!(
        refocus(&done, &stops(&refused)),
        Refocus::To(place(1, 1)),
        "the Retry now standing at Done's place"
    );
}

/// Reset Pairing Attempts gives the host back its daily attempts and a second press does what
/// its arm asked, so a stray Space or Enter must never press either: nothing moves the keyboard
/// onto them by itself, though Tab reaches them.
#[test]
fn the_keyboard_is_never_moved_onto_reset_pairing_attempts_or_a_second_press() {
    let waiting = [Block::Buttons(vec![
        button(Act::ResetAttempts, true),
        accent(Act::ShowCode, false),
    ])];
    let now = stops(&waiting);
    assert!(now[0].is_tab_stop, "a Tab stop a person reaches on purpose");
    assert_eq!(
        focus_after(place(0, 1), &now),
        None,
        "not as the block's first"
    );
    assert_eq!(focus_after(place(0, 0), &now), None, "not at its own place");
    let with_code = [code("ABCD-EFGH"), code_buttons(true)];
    let done = stops(&with_code)[1].key.clone();
    let reset_first = [
        Block::Paragraph {
            text: "The code could not be shown.".into(),
            tone: Tone::Failure,
        },
        Block::Buttons(vec![
            accent(Act::ShowCode, true),
            button(Act::ResetAttempts, true),
        ]),
    ];
    assert_eq!(
        refocus(&done, &stops(&reset_first)),
        Refocus::To(place(1, 0)),
        "the block's first, not it at the lost one's place"
    );

    // An armed block slid into the place of the block that went, its second press settled at
    // the lost control's place: its Cancel takes the keyboard.
    for (cancel, second) in [
        (Act::CancelHostArm, Act::ConfirmHost(HostArm::StopHosting)),
        (Act::CancelRestart, Act::ConfirmRestart),
    ] {
        let slid = [
            code("ABCD-EFGH"),
            Block::Armed(Box::new(Armed {
                question: "Stop hosting?".into(),
                effect: "Whoever is connected is disconnected.".into(),
                announcement: "Stop hosting.".into(),
                controls: [button(cancel, true), accent(second.clone(), true)],
            })),
        ];
        assert_eq!(
            focus_after(place(1, 1), &stops(&slid)),
            Some(place(1, 0)),
            "not {second:?} at the lost one's place"
        );
    }
}

fn failure(text: &str) -> Block {
    Block::Paragraph {
        text: text.into(),
        tone: Tone::Failure,
    }
}

/// A block's failure paragraph is a told line held as every live region is (issue #731): at
/// launch the host block's "not signed" paragraph was posted a moment before the search field
/// took the keyboard, and VoiceOver never said it. Each paragraph waits by its place among the
/// blocks; one its owner says it already said (the Welcome's step words) is drawn plain while
/// its words stand there, never turned live with the same words, which would announce it a
/// second time; new words there are held and told as any other.
#[test]
fn a_failure_paragraph_waits_out_the_settle_and_one_already_said_stays_plain() {
    let moved = Instant::now();
    let moving = Moment::moving(moved);
    let settled = Moment {
        moved: Some(moved),
        now: moved + KEYBOARD_SETTLE,
    };
    let body = Block::Paragraph {
        text: "Hosting is off.".into(),
        tone: Tone::Body,
    };
    let unsigned = "This copy of RDX is not signed.";
    let blocks = [
        failure(unsigned),
        body.clone(),
        failure("No rdx was found."),
    ];
    let mut words = FailureWords::default();

    let (voices, wake) = words.judge(&blocks, moving);
    assert_eq!(voices, HashMap::from([(0, Voice::Held), (2, Voice::Held)]));
    assert_eq!(wake, Speak::Later(KEYBOARD_SETTLE));
    let (voices, wake) = words.judge(&blocks, settled);
    assert_eq!(voices, HashMap::from([(0, Voice::Told), (2, Voice::Told)]));
    assert_eq!(wake, Speak::Now);

    words.say(vec![(0, unsigned.to_owned())]);
    let later = Moment::moving(settled.now);
    let (voices, wake) = words.judge(&blocks, later);
    assert_eq!(
        voices,
        HashMap::from([(0, Voice::Plain), (2, Voice::Told)]),
        "said by its owner: plain; the other stays told"
    );
    assert_eq!(wake, Speak::Now);

    let changed = [
        failure("Hosting could not start."),
        body.clone(),
        blocks[2].clone(),
    ];
    assert_eq!(
        words.judge(&changed, later).0[&0],
        Voice::Held,
        "new words where a said one stood"
    );
    assert_eq!(
        words.judge(&blocks, later).0[&0],
        Voice::Held,
        "the mark went with its words"
    );

    words.say(vec![(0, unsigned.to_owned())]);
    assert_eq!(words.judge(&blocks, later).0[&0], Voice::Plain);
    words.say(Vec::new());
    assert_eq!(
        words.judge(&blocks, later).0[&0],
        Voice::Held,
        "no longer said by its owner: told by itself once the keyboard settles"
    );

    let gone = [failure(unsigned), body.clone(), body];
    assert!(
        !words.judge(&gone, later).0.contains_key(&2),
        "no failure paragraph there"
    );
    assert_eq!(
        words.judge(&blocks, later).0[&2],
        Voice::Held,
        "it went, so it is new again"
    );
}
